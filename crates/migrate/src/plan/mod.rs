/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod advanced;
pub mod cutover;
pub mod data;
pub mod provisioning;
pub mod proxy;
pub mod selection;
pub mod target;
pub mod value;

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::Path;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::{Host, Url};
use vandelay_connect::error::ConnectError;
use vandelay_connect::exchange::{self, ExchangeError};
use vandelay_connect::plan::Cleartext;
use vandelay_engine::net::http::TlsPolicy;

use crate::flow::error::FieldError;
use crate::flow::fields::FieldId;
use crate::flow::parse::check_regex;
use crate::project::ProjectError;
use crate::project::atomic::{Access, Staged};

pub use self::advanced::{Advanced, LogLevel};
pub use self::cutover::{CutoverMode, CutoverPlan, DeltaSchedule};
pub use self::data::DataPlan;
pub use self::provisioning::{
    CatchAll, DkimAction, DkimRule, ExistingAccounts, PasswordPolicy, ProvisioningPlan,
};
pub use self::proxy::{Internal, ProxyPlan};
pub use self::selection::{AccountOverride, FolderFilter, OverrideError, Selection};
pub use self::target::{AccountSelector, TargetAuth, TargetPlan, TlsTrust};
pub use self::value::{HostPort, Span};
pub use vandelay_connect::SourcePlan;
pub use vandelay_connect::plan::SecretRef;

pub const FORMAT_VERSION: u32 = 1;
const PLAN_FILE: &str = "plan.toml";
const TARGET_URL: &str = "target.url";
const PROXY_URL: &str = "proxy.admin_url";
const HTTPS: &str = "https";
const SOURCE_IMAP: &str = "source.imap";
const SOURCE_SIEVE: &str = "source.sieve";
const SOURCE_TLS: &str = "source.tls";
const SOURCE_URL: &str = "source.url";
const SOURCE_RADICALE: &str = "source.radicale";
const SOURCE_NEXTCLOUD: &str = "source.nextcloud.url";
const SOURCE_SOGO_URL: &str = "source.sogo.url";
const SOURCE_MAIL: &str = "source.mail";
const SOURCE_LDAP_URL: &str = "source.ldap.url";
const SOURCE_EWS: &str = "source.ews";
const ACCOUNT_SLOT_PREFIX: &str = "accounts/";
const ACCOUNT_SLOT_SUFFIX: &str = "/password";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub format_version: u32,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourcePlan>,
    #[serde(default)]
    pub selection: Selection,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountOverride>,
    #[serde(default)]
    pub data: DataPlan,
    #[serde(default)]
    pub provisioning: ProvisioningPlan,
    #[serde(default)]
    pub cutover: CutoverPlan,
    #[serde(default)]
    pub advanced: Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Server,
    Account,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Scope::Server => "server",
            Scope::Account => "account",
        }
    }

    pub fn parse(text: &str) -> Option<Scope> {
        hashify::map!(text.as_bytes(), Scope,
            "server" => Scope::Server,
            "account" => Scope::Account,
        )
        .copied()
    }

    pub fn matches_project(self, project: Scope) -> Result<(), ProjectError> {
        if self == project {
            Ok(())
        } else {
            Err(ProjectError::ScopeChanged {
                project,
                plan: self,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlanFingerprint([u8; blake3::OUT_LEN]);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanValueError {
    #[error("expected a duration such as 300s, 5m, 2h or 1d, at most 3650d, got {0:?}")]
    Span(Box<str>),
    #[error("expected host:port, got {0:?}")]
    HostPort(Box<str>),
    #[error("expected proxy, domain or none, got {0:?}")]
    CutoverMode(Box<str>),
    #[error("expected manual or a duration such as 6h, got {0:?}")]
    DeltaSchedule(Box<str>),
    #[error("expected carry-or-temporary, temporary or external, got {0:?}")]
    PasswordPolicy(Box<str>),
    #[error("expected import, generate or skip, got {0:?}")]
    DkimAction(Box<str>),
    #[error("expected use or skip, got {0:?}")]
    ExistingAccounts(Box<str>),
    #[error("expected after-last-switch, got {0:?}")]
    CatchAll(Box<str>),
    #[error("expected normal, verbose, protocol or wire, got {0:?}")]
    LogLevel(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanIssue {
    #[error("no target is configured")]
    MissingTarget,
    #[error("no source is configured")]
    MissingSource,
    #[error("{field}: a pinned certificate needs an https URL")]
    PinWithoutTls { field: &'static str },
    #[error("{field}: a pinned certificate needs a URL with a host name")]
    PinWithoutHost { field: &'static str },
    #[error("cutover.mode = proxy needs a [proxy] section")]
    ProxyModeWithoutProxy,
    #[error("cutover.hold_logins is {found}; the maximum is {max}")]
    HoldLoginsTooLong { found: Span, max: Span },
    #[error("advanced.runner_idle is {found}; the minimum is {min}")]
    RunnerIdleTooShort { found: Span, min: Span },
    #[error("advanced.threads is {found}; the maximum is {max}")]
    TooManyThreads { found: u16, max: u16 },
    #[error("provisioning.temp_password_length is {found}; allowed is {min} to {max}")]
    TempPasswordLength { found: u8, min: u8, max: u8 },
    #[error("accounts: {address} is listed more than once")]
    DuplicateOverride { address: Box<str> },
    #[error("{field}: a URL in plan.toml must not carry a user name or password")]
    CredentialsInUrl { field: &'static str },
    #[error(
        "{field}: {host} has a pinned certificate, so the source must use TLS to it; set source.cleartext = \"forbid\" or use imaps and sieves"
    )]
    CleartextToPinnedHost { field: &'static str, host: Box<str> },
    #[error(
        "proxy.admin_url must be an https URL; the proxy admin API is never served in clear text"
    )]
    ProxyAdminNotHttps,
    #[error("{field} needs a URL with a host name and a known port")]
    UrlWithoutHost { field: FieldId },
    #[error(
        "source.nextcloud.url must be an https URL on the host and port of source.url, without a query or fragment"
    )]
    NextcloudOffHost,
    #[error("source.mail must be an https URL without a query or fragment")]
    ZimbraMailUrl,
    #[error("source.ews must be an https URL")]
    EwsNotHttps,
    #[error(
        "source.ldap.url must be an ldaps or ldap URL with a host name and no path, query or fragment"
    )]
    DirectoryUrl,
    #[error("source.ldap.base must not be blank")]
    DirectoryBase,
    #[error("{field} does not apply to a project of {} scope", scope.as_str())]
    SelectionOutOfScope { field: FieldId, scope: Scope },
    #[error(
        "selection.all and selection.csv are both set; keep selection.all to select every account or selection.csv to select the listed ones"
    )]
    SelectionAllWithCsv,
    #[error(
        "source.user: a single user's own sign-in needs scope account; in server scope use an admin or master login, or a one-row source.accounts CSV"
    )]
    UserLoginOutOfScope,
    #[error("{field}: {error}")]
    FolderRegex { field: Box<str>, error: FieldError },
    #[error(
        "accounts: {address} sets target while target.account is set; in account scope the target account is named once, by target.account"
    )]
    OverrideTargetWithAccount { address: Box<str> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanIssues(pub Box<[PlanIssue]>);

impl fmt::Display for PlanIssues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut issues = self.0.iter();
        if let Some(first) = issues.next() {
            write!(f, "{first}")?;
        }
        issues.try_for_each(|issue| write!(f, "; {issue}"))
    }
}

#[derive(Debug, Clone, Copy)]
enum SecretSection {
    Source,
    Target,
    Proxy,
}

impl Plan {
    pub fn same_secret_section(&self, other: &Plan, key: &str) -> bool {
        let head = key.split_once(['.', '/']).map_or(key, |(head, _)| head);
        let section = hashify::map!(head.as_bytes(), SecretSection,
            "source" => SecretSection::Source,
            "accounts" => SecretSection::Source,
            "target" => SecretSection::Target,
            "proxy" => SecretSection::Proxy,
        );
        match section {
            Some(SecretSection::Source) => self.source == other.source,
            Some(SecretSection::Target) => self.target == other.target,
            Some(SecretSection::Proxy) => self.proxy == other.proxy,
            None => {
                self.source == other.source
                    && self.target == other.target
                    && self.proxy == other.proxy
            }
        }
    }

    pub fn new(scope: Scope) -> Plan {
        Plan {
            format_version: FORMAT_VERSION,
            scope,
            target: None,
            proxy: None,
            source: None,
            selection: Selection::default(),
            accounts: Vec::new(),
            data: DataPlan::default(),
            provisioning: ProvisioningPlan::default(),
            cutover: CutoverPlan::default(),
            advanced: Advanced::default(),
        }
    }

    pub fn parse(text: &str) -> Result<Plan, ProjectError> {
        #[derive(Deserialize)]
        struct Version {
            format_version: Option<u32>,
        }
        let malformed = |error: toml::de::Error| ProjectError::Plan {
            reason: error.to_string().into(),
        };
        let version: Version = toml::from_str(text).map_err(malformed)?;
        match version.format_version {
            Some(FORMAT_VERSION) => toml::from_str(text).map_err(malformed),
            Some(found) => Err(ProjectError::UnsupportedFormat {
                file: PLAN_FILE,
                found,
                supported: FORMAT_VERSION,
            }),
            None => Err(ProjectError::Plan {
                reason: "missing format_version".into(),
            }),
        }
    }

    pub fn to_toml(&self) -> Result<String, ProjectError> {
        toml::to_string(self).map_err(|error| ProjectError::Plan {
            reason: error.to_string().into(),
        })
    }

    pub fn load(path: &Path, project: Scope) -> Result<(Plan, PlanFingerprint), ProjectError> {
        let bytes = fs::read(path).map_err(ProjectError::io(path))?;
        let text = str::from_utf8(&bytes).map_err(|_| ProjectError::Plan {
            reason: "plan.toml is not UTF-8".into(),
        })?;
        let plan = Plan::parse(text)?;
        plan.scope.matches_project(project)?;
        Ok((plan, PlanFingerprint::of(&bytes)))
    }

    pub fn save(&self, path: &Path) -> Result<PlanFingerprint, ProjectError> {
        let (staged, fingerprint) = self.stage(path)?;
        staged.install()?;
        Ok(fingerprint)
    }

    pub fn stage(&self, path: &Path) -> Result<(Staged, PlanFingerprint), ProjectError> {
        let text = self.to_toml()?;
        let staged = Staged::write(path, text.as_bytes(), Access::Shared)?;
        Ok((staged, PlanFingerprint::of(text.as_bytes())))
    }

    pub fn warnings(&self) -> impl Iterator<Item = &'static str> {
        self.proxy
            .as_ref()
            .filter(|proxy| proxy.target_internal.is_set())
            .map(|_| ProxyPlan::TARGET_INTERNAL_RETIRED)
            .into_iter()
    }

    pub fn validate(&self) -> Result<(), PlanIssues> {
        let mut issues = Vec::new();
        if let Some(Err(issue)) = self.target.as_ref().map(TargetPlan::tls_policy) {
            issues.push(issue);
        }
        if let Some(Err(issue)) = self.proxy.as_ref().map(ProxyPlan::tls_policy) {
            issues.push(issue);
        }
        if self.cutover.hold_logins > cutover::HOLD_LOGINS_MAX {
            issues.push(PlanIssue::HoldLoginsTooLong {
                found: self.cutover.hold_logins,
                max: cutover::HOLD_LOGINS_MAX,
            });
        }
        if self.advanced.runner_idle < advanced::RUNNER_IDLE_MIN {
            issues.push(PlanIssue::RunnerIdleTooShort {
                found: self.advanced.runner_idle,
                min: advanced::RUNNER_IDLE_MIN,
            });
        }
        if self.advanced.threads.get() > advanced::THREADS_MAX {
            issues.push(PlanIssue::TooManyThreads {
                found: self.advanced.threads.get(),
                max: advanced::THREADS_MAX,
            });
        }
        let length = self.provisioning.temp_password_length;
        if !(provisioning::TEMP_PASSWORD_LENGTH_MIN..=provisioning::TEMP_PASSWORD_LENGTH_MAX)
            .contains(&length)
        {
            issues.push(PlanIssue::TempPasswordLength {
                found: length,
                min: provisioning::TEMP_PASSWORD_LENGTH_MIN,
                max: provisioning::TEMP_PASSWORD_LENGTH_MAX,
            });
        }
        self.check_overrides(&mut issues);
        self.check_folders(&mut issues);
        self.check_selection_scope(&mut issues);
        self.check_urls(&mut issues);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(PlanIssues(issues.into_boxed_slice()))
        }
    }

    pub fn export_concurrency(&self) -> u64 {
        u64::from(self.cutover.parallel_accounts.get()) * u64::from(self.advanced.threads.get())
    }

    pub fn target(&self) -> Result<&TargetPlan, PlanIssue> {
        self.target.as_ref().ok_or(PlanIssue::MissingTarget)
    }

    pub fn target_account(&self) -> Option<&AccountSelector> {
        self.target
            .as_ref()
            .and_then(|target| target.account.as_ref())
    }

    pub fn source(&self) -> Result<&SourcePlan, PlanIssue> {
        self.source.as_ref().ok_or(PlanIssue::MissingSource)
    }

    pub fn cutover_proxy(&self) -> Result<Option<&ProxyPlan>, PlanIssue> {
        match (&self.proxy, self.cutover.mode) {
            (None, CutoverMode::Proxy) => Err(PlanIssue::ProxyModeWithoutProxy),
            (proxy, _) => Ok(proxy.as_ref()),
        }
    }

    pub fn target_tls(&self) -> Result<TlsPolicy, PlanIssue> {
        self.target()?.tls_policy()
    }

    pub fn proxy_tls(&self) -> Option<Result<TlsPolicy, PlanIssue>> {
        self.proxy.as_ref().map(ProxyPlan::tls_policy)
    }

    fn check_urls(&self, issues: &mut Vec<PlanIssue>) {
        let (api_field, api) = match &self.source {
            Some(SourcePlan::Mailcow(plan)) => (SOURCE_URL, Some(&plan.url)),
            Some(SourcePlan::MailInABox(plan)) => (SOURCE_URL, Some(&plan.url)),
            Some(SourcePlan::Zimbra(plan)) => (SOURCE_URL, Some(&plan.url)),
            Some(SourcePlan::ExchangeOnPrem(plan)) => (SOURCE_EWS, Some(&plan.ews)),
            _ => (SOURCE_URL, None),
        };
        let (imap, sieve, cleartext, source_tls) = match &self.source {
            Some(SourcePlan::Imap(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::DockerMailserver(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::IRedMail(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::Modoboa(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::Mailu(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::Dovecot(plan)) => (
                Some(&plan.imap),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::MailInABox(plan)) => (
                plan.imap.as_ref(),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::Mailcow(plan)) => (
                plan.imap.as_ref(),
                plan.sieve.as_ref(),
                plan.cleartext,
                Some(&plan.tls),
            ),
            Some(SourcePlan::Zimbra(plan)) => {
                (plan.imap.as_ref(), None, plan.cleartext, Some(&plan.tls))
            }
            Some(SourcePlan::ExchangeOnPrem(plan)) => {
                (None, None, Cleartext::Forbid, Some(&plan.tls))
            }
            Some(SourcePlan::Microsoft365(_) | SourcePlan::Google(_)) | None => {
                (None, None, Cleartext::Forbid, None)
            }
            #[cfg(feature = "synthetic")]
            Some(SourcePlan::Synthetic(_)) => (None, None, Cleartext::Forbid, None),
        };
        let (web_field, web) = match &self.source {
            Some(SourcePlan::Mailu(plan)) => (SOURCE_RADICALE, plan.radicale.as_ref()),
            Some(SourcePlan::Zimbra(plan)) => (SOURCE_MAIL, plan.mail.as_ref()),
            Some(SourcePlan::ExchangeOnPrem(plan)) => match &plan.accounts {
                exchange::Accounts::Directory(directory) => (SOURCE_LDAP_URL, Some(&directory.url)),
                exchange::Accounts::List(_) => (SOURCE_LDAP_URL, None),
            },
            Some(SourcePlan::MailInABox(plan)) => (
                SOURCE_NEXTCLOUD,
                plan.nextcloud
                    .as_ref()
                    .and_then(|nextcloud| nextcloud.url.as_ref()),
            ),
            Some(SourcePlan::IRedMail(plan)) => {
                (SOURCE_SOGO_URL, plan.sogo.as_ref().map(|sogo| &sogo.url))
            }
            _ => (SOURCE_RADICALE, None),
        };
        let source_pinned = api
            .or(imap)
            .filter(|_| source_tls.is_some_and(|tls| !tls.is_verify()));
        if source_pinned.is_some_and(|url| url.host_str().is_none()) {
            issues.push(PlanIssue::PinWithoutHost { field: SOURCE_TLS });
        }
        let urls = [
            (TARGET_URL, self.target.as_ref().map(|target| &target.url)),
            (PROXY_URL, self.proxy.as_ref().map(|proxy| &proxy.admin_url)),
            (api_field, api),
            (SOURCE_IMAP, imap),
            (SOURCE_SIEVE, sieve),
            (web_field, web),
        ];
        for (field, url) in urls {
            if url.is_some_and(|url| !url.username().is_empty() || url.password().is_some()) {
                issues.push(PlanIssue::CredentialsInUrl { field });
            }
        }
        if let Some(SourcePlan::MailInABox(plan)) = &self.source
            && matches!(plan.nextcloud_url(), Err(ConnectError::SourceUrl { .. }))
        {
            issues.push(PlanIssue::NextcloudOffHost);
        }
        if let Some(SourcePlan::Zimbra(plan)) = &self.source
            && plan.mail.is_some()
            && matches!(plan.mail_url(), Err(ConnectError::SourceUrl { .. }))
        {
            issues.push(PlanIssue::ZimbraMailUrl);
        }
        if let Some(SourcePlan::ExchangeOnPrem(plan)) = &self.source {
            if plan.ews.scheme() != HTTPS {
                issues.push(PlanIssue::EwsNotHttps);
            }
            if let exchange::Accounts::Directory(directory) = &plan.accounts {
                let url = &directory.url;
                match directory.checked() {
                    Err(ExchangeError::DirectoryUrl(_))
                        if url.username().is_empty() && url.password().is_none() =>
                    {
                        issues.push(PlanIssue::DirectoryUrl);
                    }
                    Err(ExchangeError::DirectoryBase) => issues.push(PlanIssue::DirectoryBase),
                    _ => {}
                }
            }
        }
        if let Some(Err(issue)) = self.target.as_ref().map(TargetPlan::budget_key) {
            issues.push(issue);
        }
        if self
            .proxy
            .as_ref()
            .is_some_and(|proxy| proxy.admin_url.scheme() != HTTPS)
        {
            issues.push(PlanIssue::ProxyAdminNotHttps);
        }
        if cleartext == Cleartext::Forbid {
            return;
        }
        let source_pin = source_pinned.and_then(normalized_host);
        let pinned = [
            self.target
                .as_ref()
                .filter(|target| !target.tls.is_verify())
                .and_then(|target| target.url.host_str()),
            self.proxy
                .as_ref()
                .filter(|proxy| !proxy.tls.is_verify())
                .and_then(|proxy| proxy.admin_url.host_str()),
            source_pin.as_deref(),
        ];
        for (field, url) in [(SOURCE_IMAP, imap), (SOURCE_SIEVE, sieve)] {
            let Some(url) =
                url.filter(|url| hashify::set!(url.scheme().as_bytes(), "imap", "sieve"))
            else {
                continue;
            };
            let Some(source) = normalized_host(url) else {
                continue;
            };
            let source = without_dot(&source);
            let Some(host) = pinned
                .into_iter()
                .flatten()
                .find(|pinned| without_dot(pinned).eq_ignore_ascii_case(source))
            else {
                continue;
            };
            issues.push(PlanIssue::CleartextToPinnedHost {
                field,
                host: host.into(),
            });
        }
    }

    fn check_selection_scope(&self, issues: &mut Vec<PlanIssue>) {
        let selection = &self.selection;
        let refused = match self.scope {
            Scope::Server => {
                if selection.all && selection.csv.is_some() {
                    issues.push(PlanIssue::SelectionAllWithCsv);
                }
                if self
                    .source
                    .as_ref()
                    .is_some_and(SourcePlan::uses_user_login)
                {
                    issues.push(PlanIssue::UserLoginOutOfScope);
                }
                [
                    selection
                        .account
                        .is_some()
                        .then_some(FieldId::SelectionAccount),
                    None,
                ]
            }
            Scope::Account => [
                selection.all.then_some(FieldId::SelectionAll),
                selection.csv.is_some().then_some(FieldId::SelectionCsv),
            ],
        };
        issues.extend(
            refused
                .into_iter()
                .flatten()
                .map(|field| PlanIssue::SelectionOutOfScope {
                    field,
                    scope: self.scope,
                }),
        );
    }

    fn check_overrides(&self, issues: &mut Vec<PlanIssue>) {
        let adopted = self.scope == Scope::Account
            && self
                .target
                .as_ref()
                .is_some_and(|target| target.account.is_some());
        let mut seen = HashSet::with_capacity(self.accounts.len());
        for account in &self.accounts {
            let address = account.address.as_str();
            if !seen.insert(address) {
                issues.push(PlanIssue::DuplicateOverride {
                    address: address.into(),
                });
            }
            if adopted && account.target.is_some() {
                issues.push(PlanIssue::OverrideTargetWithAccount {
                    address: address.into(),
                });
            }
        }
    }

    fn check_folders(&self, issues: &mut Vec<PlanIssue>) {
        let mut check = |folders: &FolderFilter, owner: Option<&str>| {
            for (list, items) in [("include", &folders.include), ("exclude", &folders.exclude)] {
                for item in items {
                    if let Err(error) = check_regex(item) {
                        let mut field = String::new();
                        let _ = match owner {
                            Some(address) => write!(field, "accounts[{address}].folders.{list}"),
                            None => write!(field, "data.folders.{list}"),
                        };
                        issues.push(PlanIssue::FolderRegex {
                            field: field.into_boxed_str(),
                            error,
                        });
                    }
                }
            }
        };
        check(&self.data.folders, None);
        for account in &self.accounts {
            check(&account.folders, Some(account.address.as_str()));
        }
    }
}

impl fmt::Display for PlanFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&blake3::Hash::from_bytes(self.0).to_hex())
    }
}

impl Serialize for PlanFingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PlanFingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<PlanFingerprint, D::Error> {
        let hex = String::deserialize(deserializer)?;
        blake3::Hash::from_hex(hex)
            .map(|hash| PlanFingerprint(*hash.as_bytes()))
            .map_err(D::Error::custom)
    }
}

impl PlanFingerprint {
    pub fn of(bytes: &[u8]) -> PlanFingerprint {
        PlanFingerprint(*blake3::hash(bytes).as_bytes())
    }

    pub fn of_file(path: &Path) -> Result<PlanFingerprint, ProjectError> {
        fs::read(path)
            .map(|bytes| PlanFingerprint::of(&bytes))
            .map_err(ProjectError::io(path))
    }

    pub fn matches_file(self, path: &Path) -> bool {
        PlanFingerprint::of_file(path).is_ok_and(|current| current == self)
    }
}

pub fn is_slot_key(key: &str) -> bool {
    FieldId::from_key(key.as_bytes()).is_some()
        || key
            .strip_prefix(ACCOUNT_SLOT_PREFIX)
            .and_then(|rest| rest.strip_suffix(ACCOUNT_SLOT_SUFFIX))
            .is_some_and(|address| !address.is_empty())
}

fn normalized_host(url: &Url) -> Option<String> {
    url.host_str()
        .and_then(|host| Host::parse(host).ok())
        .map(|host| host.to_string())
}

fn without_dot(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/plan/tests.rs"]
mod tests;
