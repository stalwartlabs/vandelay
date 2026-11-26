/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use time::format_description::well_known::Rfc3339;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JmapId(pub String);

impl From<String> for JmapId {
    fn from(value: String) -> Self {
        JmapId(value)
    }
}

impl From<&str> for JmapId {
    fn from(value: &str) -> Self {
        JmapId(value.to_owned())
    }
}

impl fmt::Display for JmapId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub type UtcDate = time::OffsetDateTime;

pub type Date = time::OffsetDateTime;

pub struct Lenient;

impl Lenient {
    pub const fn default_true() -> bool {
        true
    }

    pub fn bool_or_true<'de, D>(d: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<bool>::deserialize(d)?.unwrap_or(true))
    }

    pub fn bool_or_false<'de, D>(d: D) -> Result<bool, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<bool>::deserialize(d)?.unwrap_or_default())
    }

    pub fn utc_date<'de, D>(d: D) -> Result<Option<UtcDate>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<String>::deserialize(d)?
            .as_deref()
            .and_then(Lenient::parse_utc_date))
    }

    pub fn parse_utc_date(raw: &str) -> Option<UtcDate> {
        let trimmed = raw.trim();
        if let Ok(dt) = UtcDate::parse(trimmed, &Rfc3339) {
            return Some(dt);
        }
        let separated = trimmed.replacen(' ', "T", 1);
        if let Ok(dt) = UtcDate::parse(&separated, &Rfc3339) {
            return Some(dt);
        }
        UtcDate::parse(&format!("{separated}Z"), &Rfc3339).ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAddress {
    pub name: Option<String>,
    pub email: String,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/jmap/wire/common/tests.rs"]
mod tests;
