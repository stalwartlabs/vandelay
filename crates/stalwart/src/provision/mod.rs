/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod allow_ip;
pub mod apply;
pub mod desired;
pub mod index;
pub mod plan;

use std::collections::{HashMap, HashSet};

use time::{Duration, OffsetDateTime};

use crate::error::{ObjectRef, SetError};
use crate::wire::JmapId;
use desired::EmailAddress;

pub(crate) const PROJECT_TAG: &str = "vandelay:";
const INTENT_SKEW: Duration = Duration::minutes(5);
const INTENT_WINDOW: Duration = Duration::minutes(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Domain,
    DkimSignature,
    Group,
    MailingList,
    User,
    Resource,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProvisionKey {
    pub kind: ObjectKind,
    pub key: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Intent { at: OffsetDateTime },
    Created(JmapId),
    Adopted(JmapId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub origin: Origin,
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    rows: HashMap<ProvisionKey, Recorded>,
    adopt: HashSet<ProvisionKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingAccounts {
    Use,
    Conflict,
}

#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    pub project_id: &'a str,
    pub existing_accounts: ExistingAccounts,
    pub now: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owned {
    Created,
    Adopted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptReason {
    Existing,
    Operator,
    InterruptedList,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictReason {
    Exists,
    AddressTaken(Box<str>),
    KindMismatch,
    IntentUnproven,
    OtherProject,
    Collides {
        address: Box<str>,
        with: ProvisionKey,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub reason: ConflictReason,
    pub owner: Option<ObjectRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    Taken,
    OtherProject,
    Refused,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedAlias {
    pub address: EmailAddress,
    pub reason: DropReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    NoRecipients,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Rejected(SetError),
    Unconfirmed,
    NotSent,
    TooLarge,
    MissingDependency(ProvisionKey),
    MissingSecret,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Created(JmapId),
    Adopted { id: JmapId, reason: AdoptReason },
    Kept { id: JmapId, owned: Owned },
    Conflict(Conflict),
    Skipped(SkipReason),
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentFate {
    Keep,
    Clear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent<'a> {
    pub key: &'a ProvisionKey,
    pub at: OffsetDateTime,
}

impl ProvisionKey {
    pub fn new(kind: ObjectKind, key: impl Into<Box<str>>) -> ProvisionKey {
        ProvisionKey {
            kind,
            key: key.into(),
        }
    }

    pub fn dkim(domain: &str, selector: &str) -> ProvisionKey {
        let mut key = String::with_capacity(selector.len() + 1 + domain.len());
        key.push_str(selector);
        key.push('@');
        key.push_str(domain);
        ProvisionKey::new(ObjectKind::DkimSignature, key)
    }
}

impl Origin {
    pub fn target(&self) -> Option<(&JmapId, Owned)> {
        match self {
            Origin::Intent { .. } => None,
            Origin::Created(id) => Some((id, Owned::Created)),
            Origin::Adopted(id) => Some((id, Owned::Adopted)),
        }
    }
}

impl Ledger {
    pub fn record(&mut self, key: ProvisionKey, recorded: Recorded) {
        self.rows.insert(key, recorded);
    }

    pub fn adopt(&mut self, key: ProvisionKey) {
        self.adopt.insert(key);
    }

    pub fn get(&self, key: &ProvisionKey) -> Option<&Recorded> {
        self.rows.get(key)
    }

    fn adopts(&self, key: &ProvisionKey) -> bool {
        self.adopt.contains(key)
    }
}

fn intent_holds(intent_at: OffsetDateTime, created_at: Option<OffsetDateTime>) -> bool {
    created_at.is_some_and(|created| {
        created >= intent_at - INTENT_SKEW && created <= intent_at + INTENT_WINDOW
    })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/provision/tests.rs"]
mod tests;
