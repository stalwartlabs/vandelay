/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::net::IpAddr;

use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

use crate::client::{Outcome, SetOp, SetReport, XClient};
use crate::error::{SetError, SetErrorKind, StalwartError};
use crate::wire::JmapId;
use crate::wire::action::Action;
use crate::wire::allowed_ip::AllowedIp;

const ALLOW_FOR: Duration = Duration::days(7);
const REASON_PREFIX: &str = "vandelay ";
const CREATE_KEY: &str = "ip";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowed {
    Created(JmapId),
    Foreign(Option<JmapId>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extended {
    Now,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    Now,
    Already,
}

#[derive(Debug, thiserror::Error)]
pub enum AllowError {
    #[error(transparent)]
    Stalwart(#[from] StalwartError),
    #[error("allowed IP {} written, settings reload failed: {error}", .id.0)]
    ReloadPending { id: JmapId, error: StalwartError },
}

enum Creation {
    New(JmapId),
    Taken(Option<JmapId>),
}

impl AllowedIp {
    pub fn reason(project_id: &str) -> Box<str> {
        let mut reason = String::with_capacity(REASON_PREFIX.len() + project_id.len());
        reason.push_str(REASON_PREFIX);
        reason.push_str(project_id);
        reason.into()
    }

    pub fn expiry(now: OffsetDateTime) -> OffsetDateTime {
        let at = (now + ALLOW_FOR).to_offset(UtcOffset::UTC);
        at.replace_nanosecond(0).unwrap_or(at)
    }
}

impl XClient {
    pub fn allow_ip(
        &self,
        address: IpAddr,
        project_id: &str,
        now: OffsetDateTime,
    ) -> Result<Allowed, AllowError> {
        let mut text = String::with_capacity(40);
        let _ = write!(text, "{address}");
        let entry = AllowedIp {
            id: None,
            address: text.into(),
            reason: Some(AllowedIp::reason(project_id)),
            expires_at: Some(AllowedIp::expiry(now)),
        };
        let id = match self.create_ip(&entry)? {
            Creation::New(id) => id,
            Creation::Taken(_) => {
                self.reload_settings()?;
                match self.create_ip(&entry)? {
                    Creation::New(id) => id,
                    Creation::Taken(owner) => return Ok(Allowed::Foreign(owner)),
                }
            }
        };
        self.reloaded(&id)?;
        Ok(Allowed::Created(id))
    }

    pub fn extend_ip(&self, id: &JmapId, now: OffsetDateTime) -> Result<Extended, AllowError> {
        let expires_at = AllowedIp::expiry(now)
            .format(&Rfc3339)
            .map_err(|error| StalwartError::Malformed(error.to_string().into()))?;
        let report = self.set::<AllowedIp>(vec![SetOp::Update {
            id,
            patch: json!({ "expiresAt": expires_at }),
        }]);
        if report.into_updated(id)? == Extended::Gone {
            return Ok(Extended::Gone);
        }
        self.reloaded(id)?;
        Ok(Extended::Now)
    }

    pub fn revoke_ip(&self, id: &JmapId) -> Result<Deleted, AllowError> {
        let report = self.set::<AllowedIp>(vec![SetOp::Destroy { id }]);
        let deleted = report.into_destroyed(id)?;
        self.reloaded(id)?;
        Ok(deleted)
    }

    pub fn reload_settings(&self) -> Result<(), StalwartError> {
        self.action(Action::ReloadSettings).map(drop)
    }

    fn create_ip(&self, entry: &AllowedIp) -> Result<Creation, StalwartError> {
        let report = self.set(vec![SetOp::Create {
            key: CREATE_KEY,
            object: entry,
        }]);
        match report.into_single(CREATE_KEY) {
            Ok(Outcome::Created(id)) => Ok(Creation::New(id)),
            Err(StalwartError::Rejected {
                error:
                    SetError {
                        kind: SetErrorKind::PrimaryKeyViolation { owner, .. },
                        ..
                    },
                ..
            }) => Ok(Creation::Taken(owner.map(|owner| owner.id))),
            Ok(outcome) => Err(StalwartError::unconfirmed(CREATE_KEY, outcome)),
            Err(error) => Err(error),
        }
    }

    fn reloaded(&self, id: &JmapId) -> Result<(), AllowError> {
        self.reload_settings()
            .map_err(|error| AllowError::ReloadPending {
                id: id.clone(),
                error,
            })
    }
}

impl SetReport {
    fn into_updated(self, id: &JmapId) -> Result<Extended, StalwartError> {
        match self.into_single(&id.0) {
            Ok(Outcome::Updated) => Ok(Extended::Now),
            Err(StalwartError::Rejected { error, .. }) if error.kind == SetErrorKind::NotFound => {
                Ok(Extended::Gone)
            }
            Ok(outcome) => Err(StalwartError::unconfirmed(&id.0, outcome)),
            Err(error) => Err(error),
        }
    }

    fn into_destroyed(self, id: &JmapId) -> Result<Deleted, StalwartError> {
        match self.into_single(&id.0) {
            Ok(Outcome::Destroyed) => Ok(Deleted::Now),
            Err(StalwartError::Rejected { error, .. }) if error.kind == SetErrorKind::NotFound => {
                Ok(Deleted::Already)
            }
            Ok(outcome) => Err(StalwartError::unconfirmed(&id.0, outcome)),
            Err(error) => Err(error),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/provision/allow_ip/tests.rs"]
mod tests;
