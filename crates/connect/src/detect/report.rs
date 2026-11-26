/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use super::{Confidence, Evidence, Probe, SystemGuess, sanitised};
use crate::{ConnectError, SystemId};

const POSTMASTER: &str = "postmaster@";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DetectedField {
    ImapUrl,
    SieveUrl,
    TargetJmapSessionUrl,
    CaldavUrl,
    CarddavUrl,
    JmapSessionUrl,
    MicrosoftTenant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Source,
    Target,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    Domain(DomainName),
    Address(EmailAddress),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldValue {
    pub field: DetectedField,
    pub value: Box<str>,
    pub confidence: Confidence,
    pub evidence: Box<[u16]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Outcome {
    Ok { detail: Box<str> },
    Absent { detail: Box<str> },
    Failed { reason: Box<str> },
    Skipped { reason: Box<str> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLine {
    pub index: u16,
    pub probe: Probe,
    pub target: Box<str>,
    pub outcome: Outcome,
    pub millis: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub guess: Option<SystemGuess>,
    pub fields: Vec<FieldValue>,
    pub migration_proxy: Option<Evidence>,
    pub log: Vec<ProbeLine>,
}

impl DetectedField {
    pub const fn used_by(self, system: SystemId) -> bool {
        match (self, system) {
            (DetectedField::TargetJmapSessionUrl, _) => true,
            (DetectedField::MicrosoftTenant, SystemId::Google) => false,
            (DetectedField::MicrosoftTenant, _) => true,
            (
                DetectedField::ImapUrl
                | DetectedField::SieveUrl
                | DetectedField::CaldavUrl
                | DetectedField::CarddavUrl
                | DetectedField::JmapSessionUrl,
                SystemId::Google | SystemId::Microsoft365 | SystemId::ExchangeOnPrem,
            ) => false,
            (
                DetectedField::ImapUrl
                | DetectedField::SieveUrl
                | DetectedField::CaldavUrl
                | DetectedField::CarddavUrl
                | DetectedField::JmapSessionUrl,
                _,
            ) => true,
        }
    }
}

impl Query {
    pub fn domain(&self) -> &DomainName {
        match self {
            Query::Domain(domain) => domain,
            Query::Address(address) => address.domain(),
        }
    }
}

impl Query {
    pub fn address(&self) -> Cow<'_, str> {
        match self {
            Query::Address(address) => Cow::Borrowed(address.as_str()),
            Query::Domain(domain) => {
                let mut address = String::with_capacity(POSTMASTER.len() + domain.as_str().len());
                address.push_str(POSTMASTER);
                address.push_str(domain.as_str());
                Cow::Owned(address)
            }
        }
    }
}

impl FromStr for Query {
    type Err = ConnectError;

    fn from_str(text: &str) -> Result<Query, ConnectError> {
        let text = text.trim();
        let query = match text.contains('@') {
            true => EmailAddress::parse(text).map(Query::Address),
            false => DomainName::parse(text).map(Query::Domain),
        };
        query.map_err(|_| ConnectError::InvalidQuery(sanitised(text)))
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Query::Domain(domain) => domain.fmt(f),
            Query::Address(address) => address.fmt(f),
        }
    }
}

impl Outcome {
    pub fn ok(detail: &str) -> Outcome {
        Outcome::Ok {
            detail: sanitised(detail),
        }
    }

    pub fn absent(detail: &str) -> Outcome {
        Outcome::Absent {
            detail: sanitised(detail),
        }
    }

    pub fn failed(reason: impl fmt::Display) -> Outcome {
        Outcome::Failed {
            reason: sanitised(&reason.to_string()),
        }
    }

    pub fn skipped(reason: &str) -> Outcome {
        Outcome::Skipped {
            reason: sanitised(reason),
        }
    }
}

impl Detection {
    pub fn field(&self, field: DetectedField) -> Option<&FieldValue> {
        self.fields.iter().find(|value| value.field == field)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/report/tests.rs"]
mod tests;
