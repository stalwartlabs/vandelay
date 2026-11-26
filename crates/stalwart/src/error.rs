/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::Deserialize;
use serde_json::Value;
use vandelay_engine::error::Error as EngineError;
use vandelay_engine::jmap::error::JmapError;

use crate::client::Outcome;
use crate::wire::JmapId;

#[derive(Debug, thiserror::Error)]
pub enum StalwartError {
    #[error(transparent)]
    Transport(#[from] JmapError),
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("the target does not offer the Stalwart management API (urn:stalwart:jmap)")]
    NotStalwart,
    #[error("{key} rejected: {error}")]
    Rejected { key: Box<str>, error: SetError },
    #[error("{key}: outcome not confirmed ({outcome:?})")]
    Unconfirmed {
        key: Box<str>,
        outcome: Box<Outcome>,
    },
    #[error("malformed Stalwart response: {0}")]
    Malformed(Box<str>),
}

impl StalwartError {
    pub(crate) fn malformed(context: impl Into<Box<str>>) -> StalwartError {
        StalwartError::Malformed(context.into())
    }

    pub(crate) fn unconfirmed(key: &str, outcome: Outcome) -> StalwartError {
        StalwartError::Unconfirmed {
            key: key.into(),
            outcome: Box::new(outcome),
        }
    }
}

impl From<serde_json::Error> for StalwartError {
    fn from(error: serde_json::Error) -> Self {
        StalwartError::Malformed(error.to_string().into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ObjectRef {
    pub object: Box<str>,
    pub id: JmapId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum ValidationError {
    Invalid {
        property: Box<str>,
    },
    Required {
        property: Box<str>,
    },
    MaxLength {
        property: Box<str>,
        required: i64,
    },
    MinLength {
        property: Box<str>,
        required: i64,
    },
    MaxValue {
        property: Box<str>,
        required: i64,
    },
    MinValue {
        property: Box<str>,
        required: i64,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetErrorKind {
    PrimaryKeyViolation {
        property: Box<str>,
        owner: Option<ObjectRef>,
    },
    InvalidForeignKey(Option<ObjectRef>),
    ObjectIsLinked(Vec<ObjectRef>),
    Validation(Vec<ValidationError>),
    InvalidProperties(Vec<Box<str>>),
    InvalidPatch(Vec<Box<str>>),
    Forbidden,
    OverQuota,
    NotFound,
    WillDestroy,
    Other(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct SetError {
    pub kind: SetErrorKind,
    pub description: Option<Box<str>>,
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.kind)?;
        match &self.description {
            Some(description) => write!(f, ": {description}"),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSetError {
    #[serde(rename = "type")]
    kind: Box<str>,
    #[serde(default)]
    description: Option<Box<str>>,
    #[serde(default)]
    properties: Vec<Box<str>>,
    #[serde(default)]
    object_id: Option<ObjectRef>,
    #[serde(default)]
    linked_objects: Vec<ObjectRef>,
    #[serde(default)]
    validation_errors: Vec<ValidationError>,
}

#[derive(Debug, Clone, Copy)]
enum KnownSetError {
    PrimaryKeyViolation,
    InvalidForeignKey,
    ObjectIsLinked,
    ValidationFailed,
    InvalidProperties,
    InvalidPatch,
    Forbidden,
    OverQuota,
    NotFound,
    WillDestroy,
}

impl SetError {
    pub fn decode(value: &Value) -> SetError {
        match RawSetError::deserialize(value) {
            Ok(raw) => SetError::from_raw(raw),
            Err(error) => SetError {
                kind: SetErrorKind::Other("unparsable".into()),
                description: Some(error.to_string().into()),
            },
        }
    }

    fn from_raw(raw: RawSetError) -> SetError {
        let RawSetError {
            kind,
            description,
            mut properties,
            object_id,
            linked_objects,
            validation_errors,
        } = raw;
        let known = hashify::map!(kind.as_bytes(), KnownSetError,
            "primaryKeyViolation" => KnownSetError::PrimaryKeyViolation,
            "invalidForeignKey" => KnownSetError::InvalidForeignKey,
            "objectIsLinked" => KnownSetError::ObjectIsLinked,
            "validationFailed" => KnownSetError::ValidationFailed,
            "invalidProperties" => KnownSetError::InvalidProperties,
            "invalidPatch" => KnownSetError::InvalidPatch,
            "forbidden" => KnownSetError::Forbidden,
            "overQuota" => KnownSetError::OverQuota,
            "notFound" => KnownSetError::NotFound,
            "willDestroy" => KnownSetError::WillDestroy,
        );
        let kind = match known {
            Some(KnownSetError::PrimaryKeyViolation) => SetErrorKind::PrimaryKeyViolation {
                property: properties.pop().unwrap_or_default(),
                owner: object_id,
            },
            Some(KnownSetError::InvalidForeignKey) => SetErrorKind::InvalidForeignKey(object_id),
            Some(KnownSetError::ObjectIsLinked) => SetErrorKind::ObjectIsLinked(linked_objects),
            Some(KnownSetError::ValidationFailed) => SetErrorKind::Validation(validation_errors),
            Some(KnownSetError::InvalidProperties) => SetErrorKind::InvalidProperties(properties),
            Some(KnownSetError::InvalidPatch) => SetErrorKind::InvalidPatch(properties),
            Some(KnownSetError::Forbidden) => SetErrorKind::Forbidden,
            Some(KnownSetError::OverQuota) => SetErrorKind::OverQuota,
            Some(KnownSetError::NotFound) => SetErrorKind::NotFound,
            Some(KnownSetError::WillDestroy) => SetErrorKind::WillDestroy,
            None => SetErrorKind::Other(kind),
        };
        SetError { kind, description }
    }
}

impl From<JmapError> for SetError {
    fn from(error: JmapError) -> SetError {
        match error {
            JmapError::Method {
                error_type,
                description,
                ..
            } => SetError {
                kind: SetErrorKind::Other(error_type.into()),
                description: description.map(Into::into),
            },
            other => SetError {
                kind: SetErrorKind::Other("method".into()),
                description: Some(other.to_string().into()),
            },
        }
    }
}

impl SetErrorKind {
    pub(crate) fn rejected_before_execution(&self) -> bool {
        match self {
            SetErrorKind::Other(kind) => hashify::set!(
                kind.as_bytes(),
                "unknownMethod",
                "invalidArguments",
                "invalidResultReference",
                "forbidden",
                "accountNotFound",
                "accountNotSupportedByMethod",
                "accountReadOnly",
                "requestTooLarge",
                "stateMismatch",
            ),
            _ => false,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/stalwart/src/error/tests.rs"]
mod tests;
