/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Serialize};
use vandelay_connect::iredmail::sql::MAX_DATABASE;

use crate::plan::advanced::{RUNNER_IDLE_MIN, THREADS_MAX};
use crate::plan::cutover::HOLD_LOGINS_MAX;
use crate::plan::provisioning::{TEMP_PASSWORD_LENGTH_MAX, TEMP_PASSWORD_LENGTH_MIN};
use crate::plan::{DkimRule, Plan, Scope, Span};

use super::error::FlowError;
use super::id::StepId;
use super::msg::Msg;
use super::steps::{
    AUTH_KINDS, AccountDraft, AccountsDraft, CATCH_ALL, CLEARTEXT, CutoverDraft, DataDraft,
    EXISTING_ACCOUNTS, GOOGLE_ROUTES, HOST_KINDS, LOG_LEVELS, PASSWORD_POLICIES, ProvisioningDraft,
    ProxyDraft, SQL_ENGINES, SYSTEMS, SourceDraft, StartDraft, TargetDraft, USERDB_DRIVERS, always,
    never,
};
use super::value::{ChoiceSpec, CsvSchema, Kind, UrlKind, Value};
use super::view::Issue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpec {
    pub id: FieldId,
    pub step: StepId,
    pub key: &'static str,
    pub flag: &'static str,
    pub kind: Kind,
    pub label: Msg,
    pub help: Msg,
    pub required: bool,
    pub advanced: bool,
}

macro_rules! fields {
    ($($step:ident($draft:ident) {
        $($id:ident {
            key: $key:literal, flag: $flag:literal, kind: $kind:expr,
            label: $label:ident, help: $help:ident, required: $required:literal, advanced: $advanced:literal,
            leaf: $leaf:ident, visible: $visible:expr, get: $get:expr, set: $set:expr $(,)?
        })+
    })+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum FieldId {
            $($(#[serde(rename = $key)] $id),+),+
        }

        pub static FIELDS: &[FieldSpec] = &[$($(FieldSpec {
            id: FieldId::$id,
            step: StepId::$step,
            key: $key,
            flag: $flag,
            kind: $kind,
            label: Msg::$label,
            help: Msg::$help,
            required: $required,
            advanced: $advanced,
        }),+),+];

        impl FieldId {
            pub fn from_key(key: &[u8]) -> Option<FieldId> {
                hashify::map!(key, FieldId, $($($key => FieldId::$id),+),+).copied()
            }

            pub fn from_flag(flag: &[u8]) -> Option<FieldId> {
                hashify::map!(flag, FieldId, $($($flag => FieldId::$id),+),+).copied()
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum StepDraft {
            $($step(Box<$draft>)),+
        }

        impl StepDraft {
            pub fn from_plan(step: StepId, plan: &Plan) -> Option<StepDraft> {
                match step {
                    $(StepId::$step => Some(StepDraft::$step(Box::new($draft::from_plan(plan)))),)+
                    _ => None,
                }
            }

            pub fn empty(step: StepId) -> Option<StepDraft> {
                match step {
                    $(StepId::$step => Some(StepDraft::$step(Box::default())),)+
                    _ => None,
                }
            }

            pub fn step(&self) -> StepId {
                match self {
                    $(StepDraft::$step(_) => StepId::$step),+
                }
            }

            pub fn get(&self, field: FieldId) -> Value {
                match (self, field) {
                    $($((StepDraft::$step(draft), FieldId::$id) => {
                        draft.$leaf.as_ref().map_or(Value::Absent, $get)
                    })+)+
                    _ => Value::Absent,
                }
            }

            pub fn is_set(&self, field: FieldId) -> bool {
                match (self, field) {
                    $($((StepDraft::$step(draft), FieldId::$id) => draft.$leaf.is_some(),)+)+
                    _ => false,
                }
            }

            pub fn set(&mut self, field: FieldId, value: &Value) -> Result<(), FlowError> {
                match (self, field) {
                    $($((StepDraft::$step(draft), FieldId::$id) => {
                        draft.$leaf = match value {
                            Value::Absent => None,
                            value => Some(($set)(value).map_err(|error| FlowError::Field { field, error })?),
                        };
                        Ok(())
                    })+)+
                    (draft, field) => Err(FlowError::WrongStep { field, step: draft.step() }),
                }
            }

            pub fn visible(&self, field: FieldId) -> bool {
                match (self, field) {
                    $($((StepDraft::$step(draft), FieldId::$id) => ($visible)(draft),)+)+
                    _ => false,
                }
            }

            pub fn fill_defaults(&mut self) {
                match self {
                    $(StepDraft::$step(draft) => draft.fill_defaults()),+
                }
            }

            pub(super) fn build_into(self, plan: &mut Plan) -> Result<(), FlowError> {
                match self {
                    $(StepDraft::$step(draft) => draft.build_into(plan).map_err(FlowError::from)),+
                }
            }

            pub(super) fn check(step: StepId, plan: &Plan, issues: &mut Vec<Issue>) {
                match step {
                    $(StepId::$step => $draft::check(plan, issues),)+
                    _ => {}
                }
            }
        }
    };
}

const SCOPES: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: Scope::Server.as_str(),
        label: Scope::Server.label(),
    },
    ChoiceSpec {
        name: Scope::Account.as_str(),
        label: Scope::Account.label(),
    },
];

const CUTOVER_MODES: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "proxy",
        label: Msg::CutoverModeProxy,
    },
    ChoiceSpec {
        name: "domain",
        label: Msg::CutoverModeDomain,
    },
    ChoiceSpec {
        name: "none",
        label: Msg::CutoverModeNone,
    },
];

const MAX_LOGIN: u16 = 256;
const MAX_ACCOUNT_ID: u16 = 256;
const MAX_DESTINATION: u16 = 256;
const MAX_MASTER_FORM: u16 = 7;
const MAX_DKIM_RULE: u16 = 300;
const MAX_ROLE: u16 = 256;
const MAX_SCHEDULE: u16 = 16;
const MAX_DOMAIN: u16 = 253;
const MAX_CLIENT_ID: u16 = 36;
const MAX_BASE_DN: u16 = 1024;
const SPAN_MAX_SECS: u32 = secs(Span::MAX);
const HOLD_LOGINS_MAX_SECS: u32 = secs(HOLD_LOGINS_MAX);
const RUNNER_IDLE_MIN_SECS: u32 = secs(RUNNER_IDLE_MIN);

const fn secs(span: Span) -> u32 {
    assert!(span.secs() <= u32::MAX as u64);
    span.secs() as u32
}

fields! {
    Start(StartDraft) {
        Scope {
            key: "scope", flag: "scope", kind: Kind::Choice(SCOPES),
            label: FieldScope, help: FieldScopeHelp, required: true, advanced: false,
            leaf: scope, visible: always, get: StartDraft::show_scope, set: StartDraft::parse_scope,
        }
    }
    Target(TargetDraft) {
        TargetUrl {
            key: "target.url", flag: "url", kind: Kind::Url(UrlKind::Web),
            label: FieldTargetUrl, help: FieldTargetUrlHelp, required: true, advanced: false,
            leaf: url, visible: always, get: Value::text, set: Value::to_parsed,
        }
        TargetAuth {
            key: "target.auth.kind", flag: "auth", kind: Kind::Choice(AUTH_KINDS),
            label: FieldTargetAuth, help: FieldTargetAuthHelp, required: true, advanced: false,
            leaf: auth, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        TargetUser {
            key: "target.auth.user", flag: "user", kind: Kind::Text { max: MAX_LOGIN },
            label: FieldTargetUser, help: FieldTargetUserHelp, required: true, advanced: false,
            leaf: user, visible: TargetDraft::is_basic, get: Value::text, set: Value::to_text,
        }
        TargetPassword {
            key: "target.auth.password", flag: "password", kind: Kind::Secret,
            label: FieldTargetPassword, help: FieldTargetPasswordHelp, required: true, advanced: false,
            leaf: password, visible: TargetDraft::is_basic, get: Value::secret, set: Value::to_secret,
        }
        TargetToken {
            key: "target.auth.token", flag: "token", kind: Kind::Secret,
            label: FieldTargetToken, help: FieldTargetTokenHelp, required: true, advanced: false,
            leaf: token, visible: TargetDraft::is_bearer, get: Value::secret, set: Value::to_secret,
        }
        TargetTlsPin {
            key: "target.tls.sha256", flag: "tls-pin", kind: Kind::Sha256,
            label: FieldTargetTlsPin, help: FieldTargetTlsPinHelp, required: false, advanced: true,
            leaf: tls_pin, visible: always, get: Value::text, set: Value::to_parsed,
        }
        TargetAllowIp {
            key: "target.allow_ip", flag: "allow-ip", kind: Kind::Bool,
            label: FieldTargetAllowIp, help: FieldTargetAllowIpHelp, required: false, advanced: true,
            leaf: allow_ip, visible: always, get: Value::flag, set: Value::to_bool,
        }
        TargetAccountName {
            key: "target.account.name", flag: "target-account", kind: Kind::Text { max: MAX_LOGIN },
            label: FieldTargetAccountName, help: FieldTargetAccountNameHelp, required: false, advanced: false,
            leaf: account_name, visible: TargetDraft::single_account, get: Value::text, set: Value::to_text,
        }
        TargetAccountId {
            key: "target.account.id", flag: "target-account-id", kind: Kind::Text { max: MAX_ACCOUNT_ID },
            label: FieldTargetAccountId, help: FieldTargetAccountIdHelp, required: false, advanced: true,
            leaf: account_id, visible: TargetDraft::single_account_by_id, get: Value::text, set: Value::to_text,
        }
    }
    SourceDetect(ProxyDraft) {
        ProxyUrl {
            key: "proxy.admin_url", flag: "proxy", kind: Kind::Url(UrlKind::Web),
            label: FieldProxyUrl, help: FieldProxyUrlHelp, required: false, advanced: false,
            leaf: url, visible: always, get: Value::text, set: Value::to_parsed,
        }
        ProxyToken {
            key: "proxy.token", flag: "proxy-token", kind: Kind::Secret,
            label: FieldProxyToken, help: FieldProxyTokenHelp, required: true, advanced: false,
            leaf: token, visible: ProxyDraft::has_proxy, get: Value::secret, set: Value::to_secret,
        }
        ProxyTlsPin {
            key: "proxy.tls.sha256", flag: "proxy-tls-pin", kind: Kind::Sha256,
            label: FieldProxyTlsPin, help: FieldProxyTlsPinHelp, required: false, advanced: true,
            leaf: tls_pin, visible: ProxyDraft::has_proxy, get: Value::text, set: Value::to_parsed,
        }
        ProxyOldDestination {
            key: "proxy.old_destination", flag: "proxy-old", kind: Kind::Text { max: MAX_DESTINATION },
            label: FieldProxyOldDestination, help: FieldProxyOldDestinationHelp, required: true, advanced: false,
            leaf: old_destination, visible: ProxyDraft::has_proxy, get: Value::text, set: Value::to_text,
        }
        ProxyNewDestination {
            key: "proxy.new_destination", flag: "proxy-new", kind: Kind::Text { max: MAX_DESTINATION },
            label: FieldProxyNewDestination, help: FieldProxyNewDestinationHelp, required: true, advanced: false,
            leaf: new_destination, visible: ProxyDraft::has_proxy, get: Value::text, set: Value::to_text,
        }
        ProxySourceInternal {
            key: "proxy.source_internal", flag: "source-internal", kind: Kind::HostPort,
            label: FieldProxySourceInternal, help: FieldProxySourceInternalHelp, required: false, advanced: true,
            leaf: source_internal, visible: ProxyDraft::has_proxy, get: Value::text, set: Value::to_parsed,
        }
    }
    SourceAccess(SourceDraft) {
        SourceSystem {
            key: "source.system", flag: "system", kind: Kind::Choice(SYSTEMS),
            label: FieldSourceSystem, help: FieldSourceSystemHelp, required: true, advanced: false,
            leaf: system, visible: always, get: Value::choice, set: SourceDraft::parse_system,
        }
        SourceUrl {
            key: "source.url", flag: "admin-url", kind: Kind::Url(UrlKind::Web),
            label: FieldSourceUrl, help: FieldSourceUrlHelp, required: true, advanced: false,
            leaf: url, visible: SourceDraft::has_admin_url, get: Value::text, set: Value::to_parsed,
        }
        SourceApiKey {
            key: "source.api_key", flag: "api-key", kind: Kind::Secret,
            label: FieldSourceApiKey, help: FieldSourceApiKeyHelp, required: true, advanced: false,
            leaf: api_key, visible: SourceDraft::is_mailcow, get: Value::secret, set: Value::to_secret,
        }
        SourceImap {
            key: "source.imap", flag: "imap-url", kind: Kind::Url(UrlKind::Imap),
            label: FieldSourceImap, help: FieldSourceImapHelp, required: true, advanced: false,
            leaf: imap, visible: SourceDraft::is_mail_server, get: Value::text, set: Value::to_parsed,
        }
        SourceSieve {
            key: "source.sieve", flag: "sieve-url", kind: Kind::Url(UrlKind::Sieve),
            label: FieldSourceSieve, help: FieldSourceSieveHelp, required: false, advanced: false,
            leaf: sieve, visible: SourceDraft::has_sieve, get: Value::text, set: Value::to_parsed,
        }
        SourceAccounts {
            key: "source.accounts", flag: "accounts", kind: Kind::Csv(CsvSchema::Accounts),
            label: FieldSourceAccounts, help: FieldSourceAccountsHelp, required: true, advanced: false,
            leaf: accounts, visible: SourceDraft::lists_accounts, get: Value::path, set: Value::to_path,
        }
        SourceUserAddress {
            key: "source.user.address", flag: "user-address", kind: Kind::Email,
            label: FieldSourceUserAddress, help: FieldSourceUserAddressHelp, required: false, advanced: false,
            leaf: user_address, visible: SourceDraft::offers_user, get: Value::text, set: Value::to_parsed,
        }
        SourceUserLogin {
            key: "source.user.login", flag: "user-login", kind: Kind::Text { max: MAX_LOGIN },
            label: FieldSourceUserLogin, help: FieldSourceUserLoginHelp, required: false, advanced: false,
            leaf: user_login, visible: SourceDraft::has_user, get: Value::text, set: SourceDraft::parse_login,
        }
        SourceUserPassword {
            key: "source.user.password", flag: "user-password", kind: Kind::Secret,
            label: FieldSourceUserPassword, help: FieldSourceUserPasswordHelp, required: true, advanced: false,
            leaf: user_password, visible: SourceDraft::has_user, get: Value::secret, set: Value::to_secret,
        }
        SourceMasterName {
            key: "source.master.name", flag: "master-user", kind: Kind::Text { max: MAX_LOGIN },
            label: FieldSourceMasterName, help: FieldSourceMasterNameHelp, required: false, advanced: false,
            leaf: master_name, visible: SourceDraft::has_master_login, get: Value::text, set: Value::to_text,
        }
        SourceMasterPassword {
            key: "source.master.password", flag: "master-password", kind: Kind::Secret,
            label: FieldSourceMasterPassword, help: FieldSourceMasterPasswordHelp, required: true, advanced: false,
            leaf: master_password, visible: SourceDraft::takes_master_password, get: Value::secret, set: Value::to_secret,
        }
        SourceMasterForm {
            key: "source.master.form", flag: "master-form", kind: Kind::Text { max: MAX_MASTER_FORM },
            label: FieldSourceMasterForm, help: FieldSourceMasterFormHelp, required: false, advanced: true,
            leaf: master_form, visible: SourceDraft::has_master, get: Value::text, set: Value::to_parsed,
        }
        SourceCleartext {
            key: "source.cleartext", flag: "cleartext", kind: Kind::Choice(CLEARTEXT),
            label: FieldSourceCleartext, help: FieldSourceCleartextHelp, required: false, advanced: true,
            leaf: cleartext, visible: SourceDraft::is_mail_server, get: Value::choice, set: Value::to_parsed,
        }
        SourceHostKind {
            key: "source.host.kind", flag: "host-access", kind: Kind::Choice(HOST_KINDS),
            label: FieldSourceHostKind, help: FieldSourceHostKindHelp, required: false, advanced: false,
            leaf: host_kind, visible: SourceDraft::has_host, get: Value::choice, set: Value::to_parsed,
        }
        SourceHostRoot {
            key: "source.host.root", flag: "host-root", kind: Kind::Path,
            label: FieldSourceHostRoot, help: FieldSourceHostRootHelp, required: true, advanced: false,
            leaf: host_root, visible: SourceDraft::is_local_host, get: Value::path, set: Value::to_path,
        }
        SourceHostDestination {
            key: "source.host.destination", flag: "ssh", kind: Kind::Text { max: MAX_DESTINATION },
            label: FieldSourceHostDestination, help: FieldSourceHostDestinationHelp, required: true, advanced: false,
            leaf: host_destination, visible: SourceDraft::is_ssh_host, get: Value::text, set: Value::to_ssh_destination,
        }
        SourceHostIdentity {
            key: "source.host.identity", flag: "ssh-identity", kind: Kind::Path,
            label: FieldSourceHostIdentity, help: FieldSourceHostIdentityHelp, required: false, advanced: true,
            leaf: host_identity, visible: SourceDraft::is_ssh_host, get: Value::path, set: Value::to_path,
        }
        SourceHostKnownHosts {
            key: "source.host.known_hosts", flag: "ssh-known-hosts", kind: Kind::Path,
            label: FieldSourceHostKnownHosts, help: FieldSourceHostKnownHostsHelp, required: false, advanced: true,
            leaf: host_known_hosts, visible: SourceDraft::is_ssh_host, get: Value::path, set: Value::to_path,
        }
        SourceUserdbDriver {
            key: "source.userdb.driver", flag: "userdb", kind: Kind::Choice(USERDB_DRIVERS),
            label: FieldSourceUserdbDriver, help: FieldSourceUserdbDriverHelp, required: true, advanced: true,
            leaf: userdb_driver, visible: SourceDraft::is_dovecot, get: Value::choice, set: Value::to_parsed,
        }
        SourceUserdbPath {
            key: "source.userdb.path", flag: "userdb-path", kind: Kind::Path,
            label: FieldSourceUserdbPath, help: FieldSourceUserdbPathHelp, required: true, advanced: true,
            leaf: userdb_path, visible: SourceDraft::is_dovecot, get: Value::path, set: Value::to_path,
        }
        SourcePostfix {
            key: "source.postfix", flag: "postfix", kind: Kind::Path,
            label: FieldSourcePostfix, help: FieldSourcePostfixHelp, required: true, advanced: true,
            leaf: postfix, visible: SourceDraft::is_dovecot, get: Value::text, set: Value::to_parsed,
        }
        SourceOpendkim {
            key: "source.opendkim", flag: "opendkim", kind: Kind::Path,
            label: FieldSourceOpendkim, help: FieldSourceOpendkimHelp, required: false, advanced: true,
            leaf: opendkim, visible: SourceDraft::is_dovecot, get: Value::path, set: Value::to_path,
        }
        SourceDefaultDomain {
            key: "source.default_domain", flag: "default-domain", kind: Kind::Text { max: MAX_DOMAIN },
            label: FieldSourceDefaultDomain, help: FieldSourceDefaultDomainHelp, required: false, advanced: true,
            leaf: default_domain, visible: SourceDraft::is_dovecot, get: Value::text, set: Value::to_parsed,
        }
        SourceConfigDir {
            key: "source.config", flag: "dms-config", kind: Kind::Path,
            label: FieldSourceConfigDir, help: FieldSourceConfigDirHelp, required: true, advanced: false,
            leaf: config, visible: SourceDraft::is_dms, get: Value::path, set: Value::to_path,
        }
        SourceSqlEngine {
            key: "source.sql.engine", flag: "sql-engine", kind: Kind::Choice(SQL_ENGINES),
            label: FieldSourceSqlEngine, help: FieldSourceSqlEngineHelp, required: true, advanced: false,
            leaf: sql_engine, visible: SourceDraft::has_sql, get: Value::choice, set: Value::to_parsed,
        }
        SourceSqlDatabase {
            key: "source.sql.database", flag: "sql-database", kind: Kind::Text { max: MAX_DATABASE },
            label: FieldSourceSqlDatabase, help: FieldSourceSqlDatabaseHelp, required: true, advanced: false,
            leaf: sql_database, visible: SourceDraft::has_sql, get: Value::text, set: Value::to_parsed,
        }
        SourceMailuExport {
            key: "source.export", flag: "mailu-export", kind: Kind::Path,
            label: FieldSourceMailuExport, help: FieldSourceMailuExportHelp, required: true, advanced: false,
            leaf: export, visible: SourceDraft::is_mailu, get: Value::path, set: Value::to_path,
        }
        SourceDkimSelector {
            key: "source.dkim_selector", flag: "dkim-selector", kind: Kind::Text { max: MAX_DOMAIN },
            label: FieldSourceDkimSelector, help: FieldSourceDkimSelectorHelp, required: true, advanced: true,
            leaf: dkim_selector, visible: SourceDraft::is_mailu, get: Value::text, set: SourceDraft::parse_selector,
        }
        SourceRadicale {
            key: "source.radicale", flag: "radicale-url", kind: Kind::Url(UrlKind::Web),
            label: FieldSourceRadicale, help: FieldSourceRadicaleHelp, required: false, advanced: false,
            leaf: radicale, visible: SourceDraft::is_mailu, get: Value::text, set: Value::to_parsed,
        }
        SourceTlsPin {
            key: "source.tls.sha256", flag: "source-tls-pin", kind: Kind::Sha256,
            label: FieldSourceTlsPin, help: FieldSourceTlsPinHelp, required: false, advanced: true,
            leaf: tls_pin, visible: SourceDraft::has_tls, get: Value::text, set: Value::to_parsed,
        }
        SourceTenant {
            key: "source.tenant", flag: "tenant", kind: Kind::Text { max: MAX_DOMAIN },
            label: FieldSourceTenant, help: FieldSourceTenantHelp, required: true, advanced: false,
            leaf: tenant, visible: SourceDraft::is_m365, get: Value::text, set: Value::to_parsed,
        }
        SourceClientId {
            key: "source.client_id", flag: "client-id", kind: Kind::Text { max: MAX_CLIENT_ID },
            label: FieldSourceClientId, help: FieldSourceClientIdHelp, required: true, advanced: false,
            leaf: client_id, visible: SourceDraft::is_m365, get: Value::text, set: Value::to_parsed,
        }
        SourceClientSecret {
            key: "source.client_secret", flag: "client-secret", kind: Kind::Secret,
            label: FieldSourceClientSecret, help: FieldSourceClientSecretHelp, required: false, advanced: false,
            leaf: client_secret, visible: SourceDraft::is_m365, get: Value::secret, set: Value::to_secret,
        }
        SourceCertificate {
            key: "source.certificate.certificate", flag: "certificate", kind: Kind::Path,
            label: FieldSourceCertificate, help: FieldSourceCertificateHelp, required: false, advanced: false,
            leaf: certificate, visible: SourceDraft::is_m365, get: Value::path, set: Value::to_path,
        }
        SourceCertificateKey {
            key: "source.certificate.key", flag: "certificate-key", kind: Kind::Secret,
            label: FieldSourceCertificateKey, help: FieldSourceCertificateKeyHelp, required: true, advanced: false,
            leaf: certificate_key, visible: SourceDraft::has_certificate, get: Value::secret, set: Value::to_secret,
        }
        SourceServiceAccount {
            key: "source.service_account", flag: "service-account", kind: Kind::Secret,
            label: FieldSourceServiceAccount, help: FieldSourceServiceAccountHelp, required: true, advanced: false,
            leaf: service_account, visible: SourceDraft::is_google, get: Value::secret, set: Value::to_secret,
        }
        SourceAdmin {
            key: "source.admin", flag: "admin", kind: Kind::Email,
            label: FieldSourceAdmin, help: FieldSourceAdminHelp, required: true, advanced: false,
            leaf: admin, visible: SourceDraft::has_admin, get: Value::text, set: Value::to_parsed,
        }
        SourceRoute {
            key: "source.route", flag: "route", kind: Kind::Choice(GOOGLE_ROUTES),
            label: FieldSourceRoute, help: FieldSourceRouteHelp, required: false, advanced: false,
            leaf: route, visible: SourceDraft::is_google, get: Value::choice, set: Value::to_parsed,
        }
        SourceAdminPassword {
            key: "source.admin_password", flag: "admin-password", kind: Kind::Secret,
            label: FieldSourceAdminPassword, help: FieldSourceAdminPasswordHelp, required: true, advanced: false,
            leaf: admin_password, visible: SourceDraft::is_miab, get: Value::secret, set: Value::to_secret,
        }
        SourceNextcloud {
            key: "source.nextcloud.url", flag: "nextcloud-url", kind: Kind::Url(UrlKind::Web),
            label: FieldSourceNextcloud, help: FieldSourceNextcloudHelp, required: false, advanced: true,
            leaf: nextcloud, visible: SourceDraft::is_miab, get: Value::text, set: Value::to_parsed,
        }
        SourceStorageRoot {
            key: "source.storage_root", flag: "storage-root", kind: Kind::Path,
            label: FieldSourceStorageRoot, help: FieldSourceStorageRootHelp, required: false, advanced: true,
            leaf: storage_root, visible: SourceDraft::is_miab, get: Value::path, set: Value::to_path,
        }
        SourceZimbraMail {
            key: "source.mail", flag: "mail-url", kind: Kind::Url(UrlKind::Web),
            label: FieldSourceZimbraMail, help: FieldSourceZimbraMailHelp, required: false, advanced: false,
            leaf: mail_soap, visible: SourceDraft::is_zimbra, get: Value::text, set: Value::to_parsed,
        }
        SourceEws {
            key: "source.ews", flag: "ews-url", kind: Kind::Url(UrlKind::Web),
            label: FieldSourceEws, help: FieldSourceEwsHelp, required: true, advanced: false,
            leaf: ews, visible: SourceDraft::is_exchange, get: Value::text, set: Value::to_parsed,
        }
        SourceServiceUser {
            key: "source.user", flag: "service-user", kind: Kind::Text { max: MAX_LOGIN },
            label: FieldSourceServiceUser, help: FieldSourceServiceUserHelp, required: true, advanced: false,
            leaf: service_user, visible: SourceDraft::is_exchange, get: Value::text, set: SourceDraft::parse_service_user,
        }
        SourceLdapUrl {
            key: "source.ldap.url", flag: "ldap-url", kind: Kind::Url(UrlKind::Ldap),
            label: FieldSourceLdapUrl, help: FieldSourceLdapUrlHelp, required: false, advanced: false,
            leaf: ldap_url, visible: SourceDraft::offers_directory, get: Value::text, set: Value::to_parsed,
        }
        SourceLdapBase {
            key: "source.ldap.base", flag: "ldap-base", kind: Kind::Text { max: MAX_BASE_DN },
            label: FieldSourceLdapBase, help: FieldSourceLdapBaseHelp, required: true, advanced: false,
            leaf: ldap_base, visible: SourceDraft::uses_directory, get: Value::text, set: Value::to_text,
        }
        SourceLdapTlsPin {
            key: "source.ldap.tls.sha256", flag: "ldap-tls-pin", kind: Kind::Sha256,
            label: FieldSourceLdapTlsPin, help: FieldSourceLdapTlsPinHelp, required: false, advanced: true,
            leaf: ldap_tls_pin, visible: SourceDraft::uses_directory, get: Value::text, set: Value::to_parsed,
        }
    }
    Accounts(AccountsDraft) {
        SelectionAll {
            key: "selection.all", flag: "all", kind: Kind::Bool,
            label: FieldSelectionAll, help: FieldSelectionAllHelp, required: false, advanced: false,
            leaf: all, visible: always, get: Value::flag, set: Value::to_bool,
        }
        SelectionCsv {
            key: "selection.csv", flag: "from", kind: Kind::Csv(CsvSchema::Selection),
            label: FieldSelectionCsv, help: FieldSelectionCsvHelp, required: false, advanced: false,
            leaf: csv, visible: always, get: Value::path, set: Value::to_path,
        }
        SelectionIncludeDisabled {
            key: "selection.include_disabled", flag: "include-disabled", kind: Kind::Bool,
            label: FieldSelectionIncludeDisabled, help: FieldSelectionIncludeDisabledHelp, required: false, advanced: true,
            leaf: include_disabled, visible: always, get: Value::flag, set: Value::to_bool,
        }
        SelectionIncludeEmpty {
            key: "selection.include_empty", flag: "include-empty", kind: Kind::Bool,
            label: FieldSelectionIncludeEmpty, help: FieldSelectionIncludeEmptyHelp, required: false, advanced: true,
            leaf: include_empty, visible: always, get: Value::flag, set: Value::to_bool,
        }
    }
    Account(AccountDraft) {
        SelectionAccount {
            key: "selection.account", flag: "account", kind: Kind::Email,
            label: FieldSelectionAccount, help: FieldSelectionAccountHelp, required: false, advanced: false,
            leaf: account, visible: always, get: Value::text, set: Value::to_parsed,
        }
    }
    Data(DataDraft) {
        DataMail {
            key: "data.mail", flag: "mail", kind: Kind::Bool,
            label: FieldDataMail, help: FieldDataMailHelp, required: false, advanced: false,
            leaf: mail, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataCalendars {
            key: "data.calendars", flag: "calendars", kind: Kind::Bool,
            label: FieldDataCalendars, help: FieldDataCalendarsHelp, required: false, advanced: false,
            leaf: calendars, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataContacts {
            key: "data.contacts", flag: "contacts", kind: Kind::Bool,
            label: FieldDataContacts, help: FieldDataContactsHelp, required: false, advanced: false,
            leaf: contacts, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataFiles {
            key: "data.files", flag: "files", kind: Kind::Bool,
            label: FieldDataFiles, help: FieldDataFilesHelp, required: false, advanced: false,
            leaf: files, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataSieve {
            key: "data.sieve", flag: "sieve", kind: Kind::Bool,
            label: FieldDataSieve, help: FieldDataSieveHelp, required: false, advanced: false,
            leaf: sieve, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataRules {
            key: "data.rules", flag: "rules", kind: Kind::Bool,
            label: FieldDataRules, help: FieldDataRulesHelp, required: false, advanced: false,
            leaf: rules, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataVacation {
            key: "data.vacation", flag: "vacation", kind: Kind::Bool,
            label: FieldDataVacation, help: FieldDataVacationHelp, required: false, advanced: false,
            leaf: vacation, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataIdentities {
            key: "data.identities", flag: "identities", kind: Kind::Bool,
            label: FieldDataIdentities, help: FieldDataIdentitiesHelp, required: false, advanced: false,
            leaf: identities, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataForwarding {
            key: "data.forwarding", flag: "forwarding", kind: Kind::Bool,
            label: FieldDataForwarding, help: FieldDataForwardingHelp, required: false, advanced: false,
            leaf: forwarding, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataSkipJunk {
            key: "data.skip_junk", flag: "skip-junk", kind: Kind::Bool,
            label: FieldDataSkipJunk, help: FieldDataSkipJunkHelp, required: false, advanced: false,
            leaf: skip_junk, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataSkipTrash {
            key: "data.skip_trash", flag: "skip-trash", kind: Kind::Bool,
            label: FieldDataSkipTrash, help: FieldDataSkipTrashHelp, required: false, advanced: false,
            leaf: skip_trash, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataSubscribedOnly {
            key: "data.subscribed_only", flag: "subscribed-only", kind: Kind::Bool,
            label: FieldDataSubscribedOnly, help: FieldDataSubscribedOnlyHelp, required: false, advanced: false,
            leaf: subscribed_only, visible: always, get: Value::flag, set: Value::to_bool,
        }
        DataInclude {
            key: "data.folders.include", flag: "include", kind: Kind::Regexes,
            label: FieldDataInclude, help: FieldDataIncludeHelp, required: false, advanced: true,
            leaf: include, visible: always, get: Value::list, set: Value::to_list,
        }
        DataExclude {
            key: "data.folders.exclude", flag: "exclude", kind: Kind::Regexes,
            label: FieldDataExclude, help: FieldDataExcludeHelp, required: false, advanced: true,
            leaf: exclude, visible: always, get: Value::list, set: Value::to_list,
        }
    }
    Provisioning(ProvisioningDraft) {
        ProvisioningPasswords {
            key: "provisioning.passwords", flag: "passwords", kind: Kind::Choice(PASSWORD_POLICIES),
            label: FieldProvisioningPasswords, help: FieldProvisioningPasswordsHelp, required: false, advanced: false,
            leaf: passwords, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        ProvisioningCarryCleartext {
            key: "provisioning.carry_cleartext_passwords", flag: "carry-cleartext-passwords", kind: Kind::Bool,
            label: FieldProvisioningCarryCleartext, help: FieldProvisioningCarryCleartextHelp, required: false, advanced: true,
            leaf: carry_cleartext_passwords, visible: ProvisioningDraft::carries, get: Value::flag, set: Value::to_bool,
        }
        ProvisioningDkim {
            key: "provisioning.dkim", flag: "dkim", kind: Kind::List { max: MAX_DKIM_RULE },
            label: FieldProvisioningDkim, help: FieldProvisioningDkimHelp, required: false, advanced: false,
            leaf: dkim, visible: always, get: |rules: &Vec<DkimRule>| ProvisioningDraft::show_dkim(rules), set: ProvisioningDraft::parse_dkim,
        }
        ProvisioningExistingAccounts {
            key: "provisioning.existing_accounts", flag: "existing-accounts", kind: Kind::Choice(EXISTING_ACCOUNTS),
            label: FieldProvisioningExistingAccounts, help: FieldProvisioningExistingAccountsHelp, required: false, advanced: false,
            leaf: existing_accounts, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        ProvisioningCatchAll {
            key: "provisioning.catch_all", flag: "catch-all", kind: Kind::Choice(CATCH_ALL),
            label: FieldProvisioningCatchAll, help: FieldProvisioningCatchAllHelp, required: false, advanced: true,
            leaf: catch_all, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        ProvisioningQuotas {
            key: "provisioning.quotas", flag: "quotas", kind: Kind::Bool,
            label: FieldProvisioningQuotas, help: FieldProvisioningQuotasHelp, required: false, advanced: true,
            leaf: quotas, visible: always, get: Value::flag, set: Value::to_bool,
        }
        ProvisioningAliases {
            key: "provisioning.aliases", flag: "aliases", kind: Kind::Bool,
            label: FieldProvisioningAliases, help: FieldProvisioningAliasesHelp, required: false, advanced: true,
            leaf: aliases, visible: always, get: Value::flag, set: Value::to_bool,
        }
        ProvisioningListsAndGroups {
            key: "provisioning.lists_and_groups", flag: "lists-and-groups", kind: Kind::Bool,
            label: FieldProvisioningListsAndGroups, help: FieldProvisioningListsAndGroupsHelp, required: false, advanced: true,
            leaf: lists_and_groups, visible: always, get: Value::flag, set: Value::to_bool,
        }
        ProvisioningRole {
            key: "provisioning.role", flag: "role", kind: Kind::Text { max: MAX_ROLE },
            label: FieldProvisioningRole, help: FieldProvisioningRoleHelp, required: false, advanced: true,
            leaf: role, visible: always, get: Value::text, set: Value::to_text,
        }
        ProvisioningTempPasswordLength {
            key: "provisioning.temp_password_length", flag: "temp-password-length", kind: Kind::Number { min: TEMP_PASSWORD_LENGTH_MIN as i64, max: TEMP_PASSWORD_LENGTH_MAX as i64 },
            label: FieldProvisioningTempPasswordLength, help: FieldProvisioningTempPasswordLengthHelp, required: false, advanced: true,
            leaf: temp_password_length, visible: always, get: Value::number, set: Value::to_number,
        }
    }
    Cutover(CutoverDraft) {
        CutoverMode {
            key: "cutover.mode", flag: "cutover", kind: Kind::Choice(CUTOVER_MODES),
            label: FieldCutoverMode, help: FieldCutoverModeHelp, required: true, advanced: false,
            leaf: mode, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        CutoverAutoSwitch {
            key: "cutover.auto_switch", flag: "auto-switch", kind: Kind::Bool,
            label: FieldCutoverAutoSwitch, help: FieldCutoverAutoSwitchHelp, required: false, advanced: false,
            leaf: auto_switch, visible: CutoverDraft::proxy_mode, get: Value::flag, set: Value::to_bool,
        }
        CutoverHoldLogins {
            key: "cutover.hold_logins", flag: "hold-logins", kind: Kind::Duration { min: 0, max: HOLD_LOGINS_MAX_SECS },
            label: FieldHoldLogins, help: FieldHoldLoginsHelp, required: false, advanced: false,
            leaf: hold_logins, visible: CutoverDraft::proxy_mode, get: Value::span, set: Value::to_span,
        }
        CutoverMaxDeltaAge {
            key: "cutover.max_delta_age", flag: "max-delta-age", kind: Kind::Duration { min: 0, max: SPAN_MAX_SECS },
            label: FieldCutoverMaxDeltaAge, help: FieldCutoverMaxDeltaAgeHelp, required: false, advanced: true,
            leaf: max_delta_age, visible: CutoverDraft::domain_mode, get: Value::span, set: Value::to_span,
        }
        CutoverSweepLead {
            key: "cutover.sweep_lead", flag: "sweep-lead", kind: Kind::Duration { min: 0, max: SPAN_MAX_SECS },
            label: FieldCutoverSweepLead, help: FieldCutoverSweepLeadHelp, required: false, advanced: true,
            leaf: sweep_lead, visible: CutoverDraft::domain_mode, get: Value::span, set: Value::to_span,
        }
        CutoverParallelAccounts {
            key: "cutover.parallel_accounts", flag: "parallel", kind: Kind::Number { min: 1, max: u16::MAX as i64 },
            label: FieldCutoverParallelAccounts, help: FieldCutoverParallelAccountsHelp, required: false, advanced: false,
            leaf: parallel_accounts, visible: always, get: CutoverDraft::show_count, set: CutoverDraft::parse_count,
        }
        CutoverDeltas {
            key: "cutover.deltas", flag: "deltas", kind: Kind::Text { max: MAX_SCHEDULE },
            label: FieldCutoverDeltas, help: FieldCutoverDeltasHelp, required: false, advanced: false,
            leaf: deltas, visible: always, get: Value::text, set: Value::to_parsed,
        }
        CutoverCatchUp {
            key: "cutover.catch_up", flag: "catch-up", kind: Kind::Text { max: MAX_SCHEDULE },
            label: FieldCutoverCatchUp, help: FieldCutoverCatchUpHelp, required: false, advanced: true,
            leaf: catch_up, visible: CutoverDraft::switches, get: Value::text, set: Value::to_parsed,
        }
        AdvancedThreads {
            key: "advanced.threads", flag: "threads", kind: Kind::Number { min: 1, max: THREADS_MAX as i64 },
            label: FieldAdvancedThreads, help: FieldAdvancedThreadsHelp, required: false, advanced: true,
            leaf: threads, visible: always, get: CutoverDraft::show_count, set: CutoverDraft::parse_count,
        }
        AdvancedRunnerIdle {
            key: "advanced.runner_idle", flag: "runner-idle", kind: Kind::Duration { min: RUNNER_IDLE_MIN_SECS, max: SPAN_MAX_SECS },
            label: FieldAdvancedRunnerIdle, help: FieldAdvancedRunnerIdleHelp, required: false, advanced: true,
            leaf: runner_idle, visible: always, get: Value::span, set: Value::to_span,
        }
        AdvancedMaxRetries {
            key: "advanced.max_retries", flag: "max-retries", kind: Kind::Number { min: 0, max: u32::MAX as i64 },
            label: FieldAdvancedMaxRetries, help: FieldAdvancedMaxRetriesHelp, required: false, advanced: true,
            leaf: max_retries, visible: always, get: Value::number, set: Value::to_number,
        }
        AdvancedLogLevel {
            key: "advanced.log_level", flag: "log-level", kind: Kind::Choice(LOG_LEVELS),
            label: FieldAdvancedLogLevel, help: FieldAdvancedLogLevelHelp, required: false, advanced: true,
            leaf: log_level, visible: always, get: Value::choice, set: Value::to_parsed,
        }
        AdvancedRediscover {
            key: "advanced.rediscover", flag: "rediscover", kind: Kind::Bool,
            label: FieldAdvancedRediscover, help: FieldAdvancedRediscoverHelp, required: false, advanced: true,
            leaf: rediscover, visible: never, get: Value::flag, set: Value::to_bool,
        }
    }
}

const _: () = assert!(size_of::<StepDraft>() <= 16);

impl StepDraft {
    pub fn defaults(&self) -> Option<StepDraft> {
        let mut defaults = StepDraft::empty(self.step())?;
        match (&mut defaults, self) {
            (StepDraft::SourceAccess(defaults), StepDraft::SourceAccess(draft)) => {
                defaults.fill_defaults_of(draft.system);
            }
            (defaults, _) => defaults.fill_defaults(),
        }
        Some(defaults)
    }

    pub fn requires(&self, field: FieldId) -> bool {
        match (self, field) {
            (StepDraft::SourceAccess(draft), FieldId::SourceMasterPassword) => {
                draft.needs_master_password()
            }
            _ => field.spec().required,
        }
    }
}

impl FieldId {
    pub fn spec(self) -> &'static FieldSpec {
        &FIELDS[self as usize]
    }

    pub fn key(self) -> &'static str {
        self.spec().key
    }

    pub fn of_step(step: StepId) -> impl Iterator<Item = &'static FieldSpec> {
        FIELDS.iter().filter(move |spec| spec.step == step)
    }
}

impl fmt::Display for FieldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}
