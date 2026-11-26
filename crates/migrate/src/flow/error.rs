/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use thiserror::Error;

use crate::project::ProjectError;
use crate::state::page::PageError;

use super::api::{ApiError, ApiErrorKind};
use super::fields::FieldId;
use super::id::StepId;
use super::msg::{Arg, Args, Msg};
use super::value::UrlKind;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FieldError {
    #[error("is required")]
    Required,
    #[error("is longer than {max} characters")]
    TooLong { max: u16 },
    #[error("has more than {max} items")]
    TooMany { max: u32 },
    #[error("has an item containing the list separator {0:?}")]
    Separator(char),
    #[error("must be between {min} and {max}")]
    OutOfRange { min: i64, max: i64 },
    #[error("must use the {} scheme", .0.schemes())]
    Scheme(UrlKind),
    #[error("must not contain a user name or password")]
    UrlCredentials,
    #[error("is not a valid URL: {0}")]
    Url(Box<str>),
    #[error("must be a whole number")]
    Number,
    #[error("must be host:port")]
    HostPort,
    #[error("must be an email address")]
    Email,
    #[error("must be env:NAME, file:PATH or ask")]
    SecretRef,
    #[error("must be true or false")]
    Bool,
    #[error("is not one of the offered choices")]
    Choice,
    #[error("must be a duration such as 90s, 5m, 2h or 1d")]
    Duration,
    #[error("must be a size such as 512k, 25m or 2g")]
    Size,
    #[error("must be a domain name")]
    Domain,
    #[error("invalid regular expression: {0}")]
    Regex(Box<str>),
    #[error(
        "contains a literal comma; give one regex per value (repeat the key, or one per line) and write a literal comma as \\, or [,]"
    )]
    RegexComma,
    #[error("must be a SHA-256 fingerprint (64 hex digits)")]
    Sha256,
    #[error("expects a different kind of value")]
    WrongKind,
    #[error("is not valid")]
    Invalid,
    #[error(
        "cannot be ask: the key spans several lines and cannot be typed at a prompt; give file:PATH (the key file on the vandelay host) or env:NAME"
    )]
    MultiLineAsk,
}

impl FieldError {
    pub fn message(&self, field: FieldId) -> (Msg, Args) {
        let signed = |n: i64| match u64::try_from(n) {
            Ok(n) => Arg::Count(n),
            Err(_) => Arg::display(&n),
        };
        let (msg, first, second) = match self {
            FieldError::Required => (Msg::FieldRequired, None, None),
            FieldError::TooLong { max } => {
                (Msg::FieldTooLong, Some(Arg::Count(u64::from(*max))), None)
            }
            FieldError::TooMany { max } => {
                (Msg::FieldTooMany, Some(Arg::Count(u64::from(*max))), None)
            }
            FieldError::Separator(separator) => (
                Msg::FieldSeparator,
                Some(Arg::display(&separator.escape_default())),
                None,
            ),
            FieldError::OutOfRange { min, max } => {
                (Msg::FieldOutOfRange, Some(signed(*min)), Some(signed(*max)))
            }
            FieldError::Scheme(kind) => (kind.scheme_msg(), None, None),
            FieldError::UrlCredentials => (Msg::FieldUrlCredentials, None, None),
            FieldError::Url(why) => (Msg::FieldUrl, Some(Arg::Text(why.clone())), None),
            FieldError::Number => (Msg::FieldNumber, None, None),
            FieldError::HostPort => (Msg::FieldHostPort, None, None),
            FieldError::Email => (Msg::FieldEmail, None, None),
            FieldError::SecretRef => (Msg::FieldSecretRef, None, None),
            FieldError::Bool => (Msg::FieldBool, None, None),
            FieldError::Choice => (Msg::FieldChoice, None, None),
            FieldError::Duration => (Msg::FieldDuration, None, None),
            FieldError::Size => (Msg::FieldSize, None, None),
            FieldError::Domain => (Msg::FieldDomain, None, None),
            FieldError::Regex(why) => (Msg::FieldRegex, Some(Arg::Text(why.clone())), None),
            FieldError::RegexComma => (Msg::FieldRegexComma, None, None),
            FieldError::Sha256 => (Msg::FieldSha256, None, None),
            FieldError::WrongKind => (Msg::FieldWrongKind, None, None),
            FieldError::Invalid => (Msg::FieldInvalid, None, None),
            FieldError::MultiLineAsk => (Msg::FieldMultiLineAsk, None, None),
        };
        let args = [Some(Arg::Msg(field.spec().label)), first, second]
            .into_iter()
            .flatten()
            .collect();
        (msg, args)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FlowError {
    #[error("{field}: {error}")]
    Field { field: FieldId, error: FieldError },
    #[error("{0} does not apply with the current choices")]
    NotVisible(FieldId),
    #[error("{field} cannot be combined with {other}")]
    Exclusive { field: FieldId, other: FieldId },
    #[error("{step} is not reachable yet: complete {missing} first")]
    Unreachable { step: StepId, missing: StepId },
    #[error("{field} is not a field of {step}")]
    WrongStep { field: FieldId, step: StepId },
    #[error("scope is fixed for an existing project; create a new project to change it")]
    ScopeFixed,
    #[error(
        "the source system is fixed once accounts are discovered; create a new project to migrate from another system"
    )]
    SourceSystemFixed,
    #[error("this needs the project runner")]
    NeedsRunner,
    #[error("{0} does not apply to a project of this scope")]
    NotInScope(StepId),
    #[error("this session already has a project open; open another project in a new session")]
    Bound,
}

impl From<FieldId> for FlowError {
    fn from(field: FieldId) -> FlowError {
        FlowError::Field {
            field,
            error: FieldError::Required,
        }
    }
}

impl From<&FlowError> for ApiError {
    fn from(error: &FlowError) -> ApiError {
        match error {
            FlowError::Field { field, error } => {
                let (msg, args) = error.message(*field);
                ApiError {
                    field: Some(*field),
                    ..ApiError::new(ApiErrorKind::Invalid, msg, args)
                }
            }
            FlowError::Exclusive { field, other } => ApiError {
                field: Some(*field),
                ..ApiError::new(
                    ApiErrorKind::Invalid,
                    Msg::IssueExclusive,
                    Box::new([Arg::Msg(field.spec().label), Arg::Msg(other.spec().label)]),
                )
            },
            FlowError::NotVisible(field) => ApiError {
                field: Some(*field),
                ..ApiError::new(
                    ApiErrorKind::Invalid,
                    Msg::IssueNotVisible,
                    Box::new([Arg::Msg(field.spec().label)]),
                )
            },
            FlowError::Unreachable { step, missing } => ApiError::new(
                ApiErrorKind::Refused,
                Msg::IssueStepUnreachable,
                Box::new([Arg::Msg(step.title()), Arg::Msg(missing.title())]),
            ),
            FlowError::ScopeFixed => ApiError {
                field: Some(FieldId::Scope),
                ..ApiError::new(ApiErrorKind::Refused, Msg::IssueScopeFixed, Box::new([]))
            },
            FlowError::SourceSystemFixed => ApiError {
                field: Some(FieldId::SourceSystem),
                ..ApiError::new(
                    ApiErrorKind::Refused,
                    Msg::IssueSourceSystemFixed,
                    Box::new([]),
                )
            },
            FlowError::NeedsRunner => {
                ApiError::new(ApiErrorKind::Usage, Msg::ErrorNeedsRunner, Box::new([]))
            }
            FlowError::NotInScope(step) => ApiError::new(
                ApiErrorKind::Refused,
                Msg::IssueStepNotInScope,
                Box::new([Arg::Msg(step.title())]),
            ),
            FlowError::Bound => {
                ApiError::new(ApiErrorKind::Usage, Msg::ErrorSessionBound, Box::new([]))
            }
            FlowError::WrongStep { field, step } => ApiError {
                field: Some(*field),
                ..ApiError::new(
                    ApiErrorKind::Usage,
                    Msg::IssueWrongStep,
                    Box::new([Arg::Msg(field.spec().label), Arg::Msg(step.title())]),
                )
            },
        }
    }
}

impl From<&PageError> for ApiError {
    fn from(error: &PageError) -> ApiError {
        match error {
            PageError::State(error) => ApiError::from(error),
            PageError::Filter(_) | PageError::Sort { .. } => ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorEngine,
                Box::new([Arg::display(error)]),
            ),
        }
    }
}

impl From<&ProjectError> for ApiError {
    fn from(error: &ProjectError) -> ApiError {
        let (kind, msg) = match error {
            ProjectError::Failpoint(error) => return ApiError::from(error),
            ProjectError::Busy { .. } => (ApiErrorKind::Busy, Msg::ErrorBusy),
            ProjectError::ScopeChanged { .. } => (ApiErrorKind::Refused, Msg::IssueScopeFixed),
            ProjectError::Finished => (ApiErrorKind::Refused, Msg::ErrorProjectFinished),
            ProjectError::StateUninitialised | ProjectError::UnknownAccount { .. } => {
                (ApiErrorKind::NotFound, Msg::ErrorEngine)
            }
            ProjectError::AlreadyProject { .. }
            | ProjectError::Exists { .. }
            | ProjectError::RunnerVersion { .. }
            | ProjectError::SideBound { .. }
            | ProjectError::VaultWiped => (ApiErrorKind::Refused, Msg::ErrorEngine),
            ProjectError::Plan { .. }
            | ProjectError::PlanInvalid(_)
            | ProjectError::UnsupportedFormat { .. } => (ApiErrorKind::Invalid, Msg::ErrorEngine),
            ProjectError::RunnerClosed
            | ProjectError::RunnerLost
            | ProjectError::StateClosed
            | ProjectError::VaultClosed
            | ProjectError::StatePanicked
            | ProjectError::ThreadPanicked { .. }
            | ProjectError::Spawn { .. }
            | ProjectError::AccountIdRange { .. } => (ApiErrorKind::Internal, Msg::ErrorEngine),
            ProjectError::VaultKey
            | ProjectError::VaultMissing { .. }
            | ProjectError::VaultUnlockKind
            | ProjectError::KeyFile { .. } => (ApiErrorKind::Locked, Msg::ErrorEngine),
            ProjectError::TempPasswordLength { .. } => (ApiErrorKind::Invalid, Msg::ErrorEngine),
            ProjectError::Io { .. }
            | ProjectError::RunnerFile { .. }
            | ProjectError::State(_)
            | ProjectError::StateFilesMissing
            | ProjectError::StateMalformed { .. }
            | ProjectError::VaultSeal
            | ProjectError::VaultMalformed
            | ProjectError::Random => (ApiErrorKind::Archive, Msg::ErrorEngine),
        };
        let args: Args = match msg {
            Msg::ErrorEngine => Box::new([Arg::display(error)]),
            _ => Box::default(),
        };
        let field = matches!(error, ProjectError::ScopeChanged { .. }).then_some(FieldId::Scope);
        ApiError {
            field,
            ..ApiError::new(kind, msg, args)
        }
    }
}
