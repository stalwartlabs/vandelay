/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::smallvec;
use vandelay_engine::exchange::oauth::Authority;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::DomainName;

use crate::plan::{HostAccessPlan, PlanSecrets, PlanValueError, SecretRef, SecretSlot, resolve};

const GUID_LEN: usize = 36;
const GUID_DASHES: [usize; 4] = [8, 13, 18, 23];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PlanTable", into = "PlanTable")]
pub struct Plan {
    pub tenant: Tenant,
    pub client_id: ClientId,
    pub credential: AppCredentialRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCredentialRef {
    Secret(SecretRef),
    Certificate(CertificateRef),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateRef {
    pub certificate: PathBuf,
    pub key: SecretRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant(Box<str>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientId(Box<str>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanTable {
    tenant: Tenant,
    client_id: ClientId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<SecretRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    certificate: Option<CertificateRef>,
}

impl TryFrom<PlanTable> for Plan {
    type Error = PlanValueError;

    fn try_from(table: PlanTable) -> Result<Plan, PlanValueError> {
        let credential = match (table.client_secret, table.certificate) {
            (Some(secret), None) => AppCredentialRef::Secret(secret),
            (
                None,
                Some(CertificateRef {
                    key: SecretRef::Ask,
                    ..
                }),
            ) => return Err(PlanValueError::CertificateKeyAsk),
            (None, Some(certificate)) => AppCredentialRef::Certificate(certificate),
            (None, None) | (Some(_), Some(_)) => return Err(PlanValueError::AppCredential),
        };
        Ok(Plan {
            tenant: table.tenant,
            client_id: table.client_id,
            credential,
        })
    }
}

impl From<Plan> for PlanTable {
    fn from(plan: Plan) -> PlanTable {
        let (client_secret, certificate) = match plan.credential {
            AppCredentialRef::Secret(secret) => (Some(secret), None),
            AppCredentialRef::Certificate(certificate) => (None, Some(certificate)),
        };
        PlanTable {
            tenant: plan.tenant,
            client_id: plan.client_id,
            client_secret,
            certificate,
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        match &self.credential {
            AppCredentialRef::Secret(secret) => smallvec![(SecretSlot::ClientSecret, secret)],
            AppCredentialRef::Certificate(certificate) => {
                smallvec![(SecretSlot::CertificateKey, &certificate.key)]
            }
        }
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        TlsPolicy::Verify
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        match &mut self.credential {
            AppCredentialRef::Secret(secret) => secret.resolve_paths(project_root),
            AppCredentialRef::Certificate(certificate) => {
                resolve(project_root, &mut certificate.certificate);
                certificate.key.resolve_paths(project_root);
            }
        }
    }
}

impl Tenant {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Tenant {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<Tenant, PlanValueError> {
        let refuse = || PlanValueError::Tenant(s.into());
        if Authority::is_shared_tenant(s) {
            return Err(refuse());
        }
        if is_guid(s) {
            return Ok(Tenant(s.to_ascii_lowercase().into()));
        }
        let domain = DomainName::parse(s).map_err(|_| refuse())?;
        if !domain.as_str().contains('.') {
            return Err(refuse());
        }
        Ok(Tenant(domain.as_str().into()))
    }
}

impl fmt::Display for Tenant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl ClientId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ClientId {
    type Err = PlanValueError;

    fn from_str(s: &str) -> Result<ClientId, PlanValueError> {
        if is_guid(s) {
            Ok(ClientId(s.to_ascii_lowercase().into()))
        } else {
            Err(PlanValueError::ClientId(s.into()))
        }
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn is_guid(s: &str) -> bool {
    s.len() == GUID_LEN
        && s.bytes().enumerate().all(|(at, byte)| {
            if GUID_DASHES.contains(&at) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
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

string_serde!(Tenant, ClientId);

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/microsoft/plan/tests.rs"]
mod tests;
