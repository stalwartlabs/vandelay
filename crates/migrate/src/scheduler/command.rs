/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt;

use crate::flow::api::{ActionChoice, ActionOn, Actor, ApiError, FinishSteps};
use crate::flow::id::ActionId;
use crate::jobs::{AccountId, Choice, Requester, VerifyDepth};

use super::error::ActionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Continue,
    Retry,
    Accept,
}

impl Answer {
    pub const fn choice(self) -> Choice {
        match self {
            Answer::Continue => Choice::Continue,
            Answer::Retry => Choice::Retry,
            Answer::Accept => Choice::Accept,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accounts {
    Exact(Box<[AccountId]>),
    Eligible(Box<[AccountId]>),
    Open,
    All,
}

impl Default for Accounts {
    fn default() -> Accounts {
        Accounts::Exact(Box::default())
    }
}

impl Accounts {
    pub fn is_empty(&self) -> bool {
        matches!(self, Accounts::Exact(ids) if ids.is_empty())
    }
}

impl From<Vec<AccountId>> for Accounts {
    fn from(mut ids: Vec<AccountId>) -> Accounts {
        ids.sort_unstable();
        ids.dedup();
        Accounts::Exact(ids.into_boxed_slice())
    }
}

impl From<Box<[AccountId]>> for Accounts {
    fn from(ids: Box<[AccountId]>) -> Accounts {
        Accounts::from(ids.into_vec())
    }
}

impl From<&[AccountId]> for Accounts {
    fn from(ids: &[AccountId]) -> Accounts {
        Accounts::from(ids.to_vec())
    }
}

const RUNNER: &str = "runner";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Discover,
    Provision,
    Pipeline,
    Finish {
        steps: FinishSteps,
    },
    DeltaSweep {
        domain: Box<str>,
    },
    ConfirmMx {
        domain: Box<str>,
    },
    Run {
        accounts: Accounts,
    },
    RetryFailed {
        accounts: Accounts,
    },
    Rerun {
        accounts: Accounts,
    },
    Delta {
        accounts: Accounts,
    },
    Pause {
        accounts: Accounts,
    },
    Resume {
        accounts: Accounts,
    },
    Skip {
        accounts: Accounts,
    },
    Unskip {
        accounts: Accounts,
    },
    Switch {
        accounts: Accounts,
    },
    Decide {
        accounts: Accounts,
        answer: Answer,
    },
    Verify {
        accounts: Accounts,
        depth: VerifyDepth,
    },
    Complete {
        accounts: Accounts,
    },
    Select {
        accounts: Accounts,
        selected: bool,
    },
    Deselect {
        accounts: Accounts,
    },
}

impl Command {
    pub fn parse(
        action: ActionId,
        on: ActionOn,
        choice: ActionChoice,
        accounts: Accounts,
    ) -> Result<Command, ApiError> {
        let command = match (on, choice) {
            (ActionOn::Project, ActionChoice::None) => match action {
                ActionId::Discover => Some(Command::Discover),
                ActionId::Provision => Some(Command::Provision),
                ActionId::Pipeline => Some(Command::Pipeline),
                _ => None,
            },
            (ActionOn::Project, ActionChoice::Finish { steps }) if action == ActionId::Finish => {
                if steps.is_empty() {
                    return Err(ApiError::from(&ActionError::NoFinishStep));
                }
                Some(Command::Finish { steps })
            }
            (ActionOn::Domain(domain), ActionChoice::None) if !domain.is_empty() => match action {
                ActionId::DeltaSweep => Some(Command::DeltaSweep { domain }),
                ActionId::ConfirmMx => Some(Command::ConfirmMx { domain }),
                _ => None,
            },
            (ActionOn::Accounts(_), choice) if !accounts.is_empty() => {
                Command::for_accounts(action, choice, accounts)
            }
            _ => None,
        };
        command.ok_or_else(|| ApiError::from(&ActionError::Mismatch(action)))
    }

    fn for_accounts(action: ActionId, choice: ActionChoice, accounts: Accounts) -> Option<Command> {
        match choice {
            ActionChoice::None => {}
            ActionChoice::Depth(depth) => {
                return (action == ActionId::Verify).then_some(Command::Verify { accounts, depth });
            }
            ActionChoice::Finish { .. } | ActionChoice::Sample(_) => return None,
            ActionChoice::PasswordsDelivered => {
                return (action == ActionId::Switch).then_some(Command::Switch { accounts });
            }
        }
        let command = match action {
            ActionId::Run => Command::Run { accounts },
            ActionId::RetryFailed => Command::RetryFailed { accounts },
            ActionId::Rerun => Command::Rerun { accounts },
            ActionId::Delta => Command::Delta { accounts },
            ActionId::Pause => Command::Pause { accounts },
            ActionId::Resume => Command::Resume { accounts },
            ActionId::Skip => Command::Skip { accounts },
            ActionId::Unskip => Command::Unskip { accounts },
            ActionId::Switch => Command::Switch { accounts },
            ActionId::Complete => Command::Complete { accounts },
            ActionId::Verify => Command::Verify {
                accounts,
                depth: VerifyDepth::Sample,
            },
            ActionId::ContinueAnyway => Command::decide(accounts, Answer::Continue),
            ActionId::RetryStep => Command::decide(accounts, Answer::Retry),
            ActionId::AcceptVerify => Command::decide(accounts, Answer::Accept),
            _ => return None,
        };
        Some(command)
    }

    const fn decide(accounts: Accounts, answer: Answer) -> Command {
        Command::Decide { accounts, answer }
    }

    pub const fn action(&self) -> ActionId {
        match self {
            Command::Discover => ActionId::Discover,
            Command::Provision => ActionId::Provision,
            Command::Pipeline => ActionId::Pipeline,
            Command::Finish { .. } => ActionId::Finish,
            Command::DeltaSweep { .. } => ActionId::DeltaSweep,
            Command::ConfirmMx { .. } => ActionId::ConfirmMx,
            Command::Run { .. } => ActionId::Run,
            Command::RetryFailed { .. } => ActionId::RetryFailed,
            Command::Rerun { .. } => ActionId::Rerun,
            Command::Delta { .. } => ActionId::Delta,
            Command::Pause { .. } => ActionId::Pause,
            Command::Resume { .. } => ActionId::Resume,
            Command::Skip { .. } => ActionId::Skip,
            Command::Unskip { .. } => ActionId::Unskip,
            Command::Switch { .. } => ActionId::Switch,
            Command::Decide { answer, .. } => match answer {
                Answer::Continue => ActionId::ContinueAnyway,
                Answer::Retry => ActionId::RetryStep,
                Answer::Accept => ActionId::AcceptVerify,
            },
            Command::Verify { .. } => ActionId::Verify,
            Command::Complete { .. } => ActionId::Complete,
            Command::Select { selected: true, .. } => ActionId::Unskip,
            Command::Select {
                selected: false, ..
            }
            | Command::Deselect { .. } => ActionId::Skip,
        }
    }

    pub const fn runs_selection_stage(&self) -> bool {
        matches!(
            self,
            Command::Provision
                | Command::Run {
                    accounts: Accounts::Open
                }
        )
    }

    pub const fn accounts(&self) -> Option<&Accounts> {
        match self {
            Command::Run { accounts }
            | Command::RetryFailed { accounts }
            | Command::Rerun { accounts }
            | Command::Delta { accounts }
            | Command::Pause { accounts }
            | Command::Resume { accounts }
            | Command::Skip { accounts }
            | Command::Unskip { accounts }
            | Command::Switch { accounts }
            | Command::Decide { accounts, .. }
            | Command::Verify { accounts, .. }
            | Command::Complete { accounts }
            | Command::Select { accounts, .. }
            | Command::Deselect { accounts } => Some(accounts),
            Command::Discover
            | Command::Provision
            | Command::Pipeline
            | Command::Finish { .. }
            | Command::DeltaSweep { .. }
            | Command::ConfirmMx { .. } => None,
        }
    }

    pub const fn needs_confirm(&self) -> bool {
        self.action().needs_confirm()
    }

    pub fn domain(&self) -> Option<&str> {
        match self {
            Command::DeltaSweep { domain } | Command::ConfirmMx { domain } => Some(domain),
            _ => None,
        }
    }

    pub const fn choice(&self) -> ActionChoice {
        match self {
            Command::Verify { depth, .. } => ActionChoice::Depth(*depth),
            Command::Finish { steps } => ActionChoice::Finish { steps: *steps },
            _ => ActionChoice::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Initiator {
    Operator(Actor),
    Pipeline,
    Schedule,
}

impl Initiator {
    pub const fn is_operator(&self) -> bool {
        matches!(self, Initiator::Operator(_))
    }

    pub const fn requester(&self) -> Requester {
        match self {
            Initiator::Operator(_) => Requester::Operator,
            Initiator::Pipeline => Requester::Pipeline,
            Initiator::Schedule => Requester::Schedule,
        }
    }

    pub(super) fn actor(&self) -> Cow<'static, str> {
        match self {
            Initiator::Operator(_) => Cow::Owned(self.to_string()),
            Initiator::Pipeline | Initiator::Schedule => Cow::Borrowed(RUNNER),
        }
    }
}

impl fmt::Display for Initiator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Initiator::Operator(Actor::Cli { user, host }) => write!(f, "cli:{user}@{host}"),
            Initiator::Operator(Actor::Tui { user, host }) => write!(f, "tui:{user}@{host}"),
            Initiator::Operator(Actor::Web { session }) => write!(f, "web:{session}"),
            Initiator::Pipeline | Initiator::Schedule => f.write_str(RUNNER),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/command/tests.rs"]
mod tests;
