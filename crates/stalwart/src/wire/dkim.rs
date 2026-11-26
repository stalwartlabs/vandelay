/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use time::OffsetDateTime;
use vandelay_engine::logging::BodyTrace;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use super::{JmapId, XObject};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DkimSignature {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    #[serde(rename = "@type")]
    pub algorithm: DkimAlgorithm,
    pub domain_id: JmapId,
    pub selector: Box<str>,
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<PrivateKeyPem>,
    #[serde(default, skip_serializing)]
    pub public_key: Option<Box<str>>,
    #[serde(default, skip_serializing, with = "time::serde::rfc3339::option")]
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DkimAlgorithm {
    Dkim1RsaSha256,
    Dkim1Ed25519Sha256,
    Dkim2RsaSha256,
    Dkim2Ed25519Sha256,
    Dkim2MlDsa44,
}

#[derive(Clone, PartialEq, Eq)]
pub struct PrivateKeyPem(Zeroizing<Box<str>>);

impl PrivateKeyPem {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<&str> for PrivateKeyPem {
    fn from(value: &str) -> PrivateKeyPem {
        PrivateKeyPem(Zeroizing::new(Box::from(value)))
    }
}

impl From<String> for PrivateKeyPem {
    fn from(value: String) -> PrivateKeyPem {
        let value = Zeroizing::new(value);
        PrivateKeyPem::from(value.as_str())
    }
}

impl ZeroizeOnDrop for PrivateKeyPem {}

impl fmt::Debug for PrivateKeyPem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivateKeyPem(redacted)")
    }
}

impl Serialize for PrivateKeyPem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("@type", "Text")?;
        map.serialize_entry("secret", self.expose())?;
        map.end()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DkimFilter<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_id: Option<&'a str>,
}

impl XObject for DkimSignature {
    const NAME: &'static str = "x:DkimSignature";
    const SET_TRACE: BodyTrace = BodyTrace::Redact;
    type Filter<'a> = DkimFilter<'a>;
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/wire/dkim/tests.rs"]
mod tests;
