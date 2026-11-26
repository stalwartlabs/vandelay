/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::SmallVec;
use url::Host;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::stream;
use vandelay_engine::net::tls::{CertFingerprint, FingerprintError};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use crate::csv::MAX_FIELD;

pub use url::Url;

pub use crate::SourcePlan;
pub use crate::host::HostAccess as HostAccessPlan;

const DEFAULT_SEPARATOR: char = '*';
const ASK: &str = "ask";
const AUTHZID: &str = "authzid";
const MASTER_PASSWORD_KEY: &str = "source.master.password";
const CLIENT_SECRET_KEY: &str = "source.client_secret";
const CERTIFICATE_KEY_KEY: &str = "source.certificate.key";
const SERVICE_ACCOUNT_KEY: &str = "source.service_account";
const API_KEY_KEY: &str = "source.api_key";
const ACCOUNTS_KEY_PREFIX: &str = "accounts/";
const PASSWORD_KEY_SUFFIX: &str = "/password";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanValueError {
    #[error(
        "expected a secret reference (env:NAME, file:PATH or ask); clear-text passwords are not accepted"
    )]
    SecretRef,
    #[error(
        "expected authzid or a one-character ASCII punctuation separator other than @ . \" \\ /, got {0:?}"
    )]
    MasterForm(Box<str>),
    #[error("expected forbid or allow, got {0:?}")]
    Cleartext(Box<str>),
    #[error("expected passwd-file or csv, got {0:?}")]
    UserdbDriver(Box<str>),
    #[error("set exactly one of accounts (the account list) or user (one account's own sign-in)")]
    AccountsOrUser,
    #[error("user signs in with its own password; a master user goes with an account list")]
    MasterWithUser,
    #[error("user.login is longer than {MAX_FIELD} bytes or has control characters")]
    UserLogin,
    #[error(
        "expected the tenant id or a tenant domain, got {0:?} (the shared authorities common, organizations and consumers cannot sign in an app)"
    )]
    Tenant(Box<str>),
    #[error("expected the application (client) id as a GUID, got {0:?}")]
    ClientId(Box<str>),
    #[error("set exactly one of client_secret or certificate")]
    AppCredential,
    #[error(
        "certificate.key cannot be ask: a PEM private key comes from a file or an environment variable"
    )]
    CertificateKeyAsk,
    #[error(
        "service_account cannot be ask: the JSON key file comes from a file or an environment variable"
    )]
    ServiceAccountAsk,
    #[error("expected api or imap, got {0:?}")]
    Route(Box<str>),
}

macro_rules! string_serde {
    ($($ty:ty),+) => {
        $(
            impl Serialize for $ty {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.collect_str(self)
                }
            }

            impl<'de> Deserialize<'de> for $ty {
                fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<$ty, D::Error> {
                    String::deserialize(deserializer)?.parse().map_err(D::Error::custom)
                }
            }
        )+
    };
}

string_serde!(SecretRef, MasterForm, Cleartext, Pin);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretRef {
    Env(Box<str>),
    File(PathBuf),
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretSlot<'a> {
    MasterPassword,
    ClientSecret,
    CertificateKey,
    ServiceAccountKey,
    ApiKey,
    AccountPassword(&'a EmailAddress),
}

pub type PlanSecrets<'a> = SmallVec<[(SecretSlot<'a>, &'a SecretRef); 2]>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterUser {
    pub name: Box<str>,
    pub password: SecretRef,
    #[serde(default)]
    pub form: MasterForm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterForm {
    Separator(char),
    Authzid,
}

impl Default for MasterForm {
    fn default() -> MasterForm {
        MasterForm::Separator(DEFAULT_SEPARATOR)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cleartext {
    #[default]
    Forbid,
    Allow,
}

impl From<Cleartext> for stream::Cleartext {
    fn from(cleartext: Cleartext) -> stream::Cleartext {
        match cleartext {
            Cleartext::Forbid => stream::Cleartext::Forbid,
            Cleartext::Allow => stream::Cleartext::Allow,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "TlsTable", into = "TlsTable")]
pub enum TlsTrust {
    #[default]
    Verify,
    Pinned {
        sha256: CertFingerprint,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<Pin>,
}

#[derive(Clone, Copy)]
struct Pin(CertFingerprint);

impl TlsTrust {
    pub fn is_verify(&self) -> bool {
        matches!(self, TlsTrust::Verify)
    }

    pub fn policy(&self, url: &Url) -> TlsPolicy {
        match (self, url.host_str()) {
            (TlsTrust::Pinned { sha256 }, Some(host)) => match Host::parse(host) {
                Ok(host) => TlsPolicy::pinned(&host.to_string(), *sha256),
                Err(_) => TlsPolicy::pinned(host, *sha256),
            },
            _ => TlsPolicy::Verify,
        }
    }
}

impl From<TlsTable> for TlsTrust {
    fn from(table: TlsTable) -> TlsTrust {
        match table.sha256 {
            Some(Pin(sha256)) => TlsTrust::Pinned { sha256 },
            None => TlsTrust::Verify,
        }
    }
}

impl From<TlsTrust> for TlsTable {
    fn from(trust: TlsTrust) -> TlsTable {
        TlsTable {
            sha256: match trust {
                TlsTrust::Verify => None,
                TlsTrust::Pinned { sha256 } => Some(Pin(sha256)),
            },
        }
    }
}

impl FromStr for Pin {
    type Err = FingerprintError;

    fn from_str(s: &str) -> Result<Pin, FingerprintError> {
        s.parse().map(Pin)
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl SecretRef {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        if let SecretRef::File(path) = self {
            resolve(project_root, path);
        }
    }
}

impl SecretSlot<'_> {
    pub const FIELDS: &[SecretSlot<'static>] = &[
        SecretSlot::MasterPassword,
        SecretSlot::ClientSecret,
        SecretSlot::CertificateKey,
        SecretSlot::ServiceAccountKey,
        SecretSlot::ApiKey,
    ];

    pub fn key(&self) -> Cow<'static, str> {
        match self {
            SecretSlot::MasterPassword => Cow::Borrowed(MASTER_PASSWORD_KEY),
            SecretSlot::ClientSecret => Cow::Borrowed(CLIENT_SECRET_KEY),
            SecretSlot::CertificateKey => Cow::Borrowed(CERTIFICATE_KEY_KEY),
            SecretSlot::ServiceAccountKey => Cow::Borrowed(SERVICE_ACCOUNT_KEY),
            SecretSlot::ApiKey => Cow::Borrowed(API_KEY_KEY),
            SecretSlot::AccountPassword(address) => {
                let address = address.as_str();
                let mut key = String::with_capacity(
                    ACCOUNTS_KEY_PREFIX.len() + address.len() + PASSWORD_KEY_SUFFIX.len(),
                );
                key.push_str(ACCOUNTS_KEY_PREFIX);
                key.push_str(address);
                key.push_str(PASSWORD_KEY_SUFFIX);
                Cow::Owned(key)
            }
        }
    }
}

impl MasterUser {
    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.password.resolve_paths(project_root);
    }
}

pub fn resolve(project_root: &Path, path: &mut PathBuf) {
    if path.is_relative() {
        *path = project_root.join(&*path);
    }
}

impl FromStr for SecretRef {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<SecretRef, PlanValueError> {
        let Some((tag, value)) = s.split_once(':') else {
            return if s == ASK {
                Ok(SecretRef::Ask)
            } else {
                Err(PlanValueError::SecretRef)
            };
        };
        if value.is_empty() {
            return Err(PlanValueError::SecretRef);
        }
        hashify::fnc_map!(tag.as_bytes(),
            "env" => Ok(SecretRef::Env(value.into())),
            "file" => Ok(SecretRef::File(PathBuf::from(value))),
            _ => Err(PlanValueError::SecretRef)
        )
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretRef::Env(name) => write!(f, "env:{name}"),
            SecretRef::File(path) => write!(f, "file:{}", path.display()),
            SecretRef::Ask => f.write_str(ASK),
        }
    }
}

impl FromStr for MasterForm {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<MasterForm, PlanValueError> {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some(separator), None)
                if separator.is_ascii_punctuation()
                    && !matches!(separator, '@' | '.' | '"' | '\\' | '/') =>
            {
                Ok(MasterForm::Separator(separator))
            }
            _ if s == AUTHZID => Ok(MasterForm::Authzid),
            _ => Err(PlanValueError::MasterForm(s.into())),
        }
    }
}

impl fmt::Display for MasterForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MasterForm::Separator(separator) => write!(f, "{separator}"),
            MasterForm::Authzid => f.write_str(AUTHZID),
        }
    }
}

impl FromStr for Cleartext {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<Cleartext, PlanValueError> {
        hashify::fnc_map!(s.as_bytes(),
            "forbid" => Ok(Cleartext::Forbid),
            "allow" => Ok(Cleartext::Allow),
            _ => Err(PlanValueError::Cleartext(s.into()))
        )
    }
}

impl fmt::Display for Cleartext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Cleartext::Forbid => "forbid",
            Cleartext::Allow => "allow",
        })
    }
}

pub mod optional_domain {
    use super::{Deserialize, Deserializer, DomainName, Serializer};
    use serde::de::Error as _;

    pub fn serialize<S: Serializer>(
        domain: &Option<DomainName>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match domain {
            Some(domain) => serializer.serialize_some(domain.as_str()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<DomainName>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|name| DomainName::parse(&name).map_err(D::Error::custom))
            .transpose()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/plan/tests.rs"]
mod tests;
