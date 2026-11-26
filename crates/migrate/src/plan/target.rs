/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use url::Url;
use vandelay_connect::identity::Identity;
use vandelay_engine::net::budget::BudgetKey;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::tls::{CertFingerprint, FingerprintError};

use super::value::string_serde;
use super::{HTTPS, PlanIssue, Scope, SecretRef};
use crate::flow::fields::FieldId;

const ACCOUNT_NOT_SET: &str = "not set";
const URL_KEY: &str = "url";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetPlan {
    pub url: Url,
    pub auth: TargetAuth,
    #[serde(default = "allow_ip_default")]
    pub allow_ip: bool,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountSelector>,
}

impl TargetPlan {
    pub(crate) fn identity(&self, scope: Scope) -> Box<str> {
        let identity = Identity::default().url(URL_KEY, &self.url);
        match (scope, &self.account) {
            (Scope::Server, _) => identity,
            (Scope::Account, Some(AccountSelector::Name(name))) => {
                identity.text("account.name", name)
            }
            (Scope::Account, Some(AccountSelector::Id(id))) => identity.text("account.id", id),
            (Scope::Account, None) => identity.text("account", ACCOUNT_NOT_SET),
        }
        .finish()
    }

    pub(crate) fn logged_identity(identity: &str) -> Cow<'_, str> {
        Identity::logged(identity, URL_KEY)
    }

    pub fn tls_policy(&self) -> Result<TlsPolicy, PlanIssue> {
        self.tls.policy_for(&self.url, "target.tls")
    }

    pub fn budget_key(&self) -> Result<BudgetKey, PlanIssue> {
        match (self.url.host_str(), self.url.port_or_known_default()) {
            (Some(host), Some(port)) if !host.is_empty() => {
                Ok(BudgetKey::origin(self.url.scheme(), host, port))
            }
            _ => Err(PlanIssue::UrlWithoutHost {
                field: FieldId::TargetUrl,
            }),
        }
    }
}

const fn allow_ip_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum TargetAuth {
    Basic { user: Box<str>, password: SecretRef },
    Bearer { token: SecretRef },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum AccountSelector {
    Name(Box<str>),
    Id(Box<str>),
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

string_serde!(Pin);

impl FromStr for Pin {
    type Err = FingerprintError;

    fn from_str(s: &str) -> Result<Pin, Self::Err> {
        s.parse().map(Pin)
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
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

impl TlsTrust {
    pub fn is_verify(&self) -> bool {
        matches!(self, TlsTrust::Verify)
    }

    pub(crate) fn pin(self) -> Option<CertFingerprint> {
        match self {
            TlsTrust::Verify => None,
            TlsTrust::Pinned { sha256 } => Some(sha256),
        }
    }

    pub(crate) fn from_pin(pin: Option<CertFingerprint>) -> TlsTrust {
        pin.map_or(TlsTrust::Verify, |sha256| TlsTrust::Pinned { sha256 })
    }

    pub fn policy_for(&self, url: &Url, field: &'static str) -> Result<TlsPolicy, PlanIssue> {
        match self {
            TlsTrust::Verify => Ok(TlsPolicy::Verify),
            TlsTrust::Pinned { sha256 } => {
                if url.scheme() != HTTPS {
                    return Err(PlanIssue::PinWithoutTls { field });
                }
                let host = url.host_str().ok_or(PlanIssue::PinWithoutHost { field })?;
                Ok(TlsPolicy::pinned(host, *sha256))
            }
        }
    }
}
