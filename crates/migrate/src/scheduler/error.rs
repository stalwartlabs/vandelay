/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use thiserror::Error;

use crate::flow::api::{ApiError, ApiErrorKind, Confirmation};
use crate::flow::fields::FieldId;
use crate::flow::id::ActionId;
use crate::flow::msg::{Arg, Msg};
use crate::jobs::{AccountId, InvalidTransition};
use crate::preflight::report::PreflightRefusal;
use crate::project::ProjectError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountList(pub Box<[AccountId]>);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateCounts(pub Box<[(&'static str, u32)]>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyRun {
    NoAccounts,
    NoneSelected,
}

#[derive(Debug, Error)]
pub enum ActionError {
    #[error(transparent)]
    Project(#[from] ProjectError),
    #[error("account {0} does not exist")]
    NotFound(AccountId),
    #[error("domain {0} is not in the project")]
    UnknownDomain(Box<str>),
    #[error("account {account}: {reason}")]
    Refused {
        account: AccountId,
        reason: InvalidTransition,
    },
    #[error("domain {domain}: accounts {accounts} never completed a delta")]
    Blocked {
        domain: Box<str>,
        accounts: AccountList,
    },
    #[error("domain {0} has no domain-mode accounts")]
    NoAccounts(Box<str>),
    #[error("{0}")]
    Preflight(PreflightRefusal),
    #[error("the action affects {} accounts", .current.count)]
    Confirm {
        current: Confirmation,
        changed: bool,
    },
    #[error("{0} does not take this target or choice")]
    Mismatch(ActionId),
    #[error("{0} is not a scheduler action")]
    Unsupported(ActionId),
    #[error("no Finish step is ticked; tick at least one step to run")]
    NoFinishStep,
    #[error("no account can take {} now{states}", .action.cli())]
    NoneEligible {
        action: ActionId,
        states: StateCounts,
    },
    #[error("{0}")]
    EmptyRun(EmptyRun),
    #[error(
        "{0} is skipped by its [[accounts]] override; run `migrate account-set {0} skip=false` first"
    )]
    SkipOverride(Box<str>),
    #[error(
        "the secret store is still needed by open accounts {0}; finish them or leave out the vault step"
    )]
    VaultInUse(AccountList),
    #[error("{text}")]
    Stage { field: FieldId, text: Box<str> },
}

impl fmt::Display for StateCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut counts = self.0.iter();
        if let Some((state, count)) = counts.next() {
            write!(f, ": {count} {state}")?;
        }
        counts.try_for_each(|(state, count)| write!(f, ", {count} {state}"))
    }
}

impl fmt::Display for EmptyRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            EmptyRun::NoAccounts => {
                "no account is discovered yet; run `migrate discover` or `migrate run --plan`"
            }
            EmptyRun::NoneSelected => {
                "no account is selected; set `selection.all` or `selection.csv` (`migrate select`), or name accounts with `--accounts`"
            }
        })
    }
}

impl fmt::Display for AccountList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ids = self.0.iter();
        if let Some(first) = ids.next() {
            write!(f, "{first}")?;
        }
        ids.try_for_each(|id| write!(f, ", {id}"))
    }
}

impl From<&ActionError> for ApiError {
    fn from(error: &ActionError) -> ApiError {
        let kind = match error {
            ActionError::Project(error) => return ApiError::from(error),
            ActionError::NotFound(_) | ActionError::UnknownDomain(_) => ApiErrorKind::NotFound,
            ActionError::Refused { .. }
            | ActionError::Blocked { .. }
            | ActionError::NoAccounts(_)
            | ActionError::NoneEligible { .. }
            | ActionError::EmptyRun(_)
            | ActionError::Preflight(_)
            | ActionError::SkipOverride(_)
            | ActionError::VaultInUse(_) => ApiErrorKind::Refused,
            ActionError::Stage { field, .. } => {
                let mut api = ApiError::new(
                    ApiErrorKind::Invalid,
                    Msg::ErrorEngine,
                    Box::new([Arg::display(error)]),
                );
                api.field = Some(*field);
                return api;
            }
            ActionError::Confirm { current, changed } => {
                return ApiError::new(
                    ApiErrorKind::Refused,
                    if *changed {
                        Msg::ErrorConfirmChanged
                    } else {
                        Msg::ErrorConfirm
                    },
                    Box::new([Arg::Count(u64::from(current.count)), current.token_arg()]),
                );
            }
            ActionError::Mismatch(_) | ActionError::Unsupported(_) | ActionError::NoFinishStep => {
                ApiErrorKind::Usage
            }
        };
        ApiError::new(kind, Msg::ErrorEngine, Box::new([Arg::display(error)]))
    }
}
