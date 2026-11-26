/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use blake3::Hasher;
use serde::Serialize;

use super::command::Command;
use super::store::Account;
use crate::flow::api::Confirmation;
use crate::flow::id::ActionId;
use crate::jobs::{AccountId, Decision, JobState};
use crate::project::ProjectError;

const SEPARATOR: u8 = 0;
const OPEN: &str = "open";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Basis {
    None,
    Decision {
        state: JobState,
        decision: Option<Decision>,
    },
    Finish(JobState),
}

impl Basis {
    pub(super) const fn of(action: ActionId, account: &Account) -> Basis {
        match action {
            ActionId::ContinueAnyway | ActionId::RetryStep | ActionId::AcceptVerify => {
                Basis::Decision {
                    state: account.state,
                    decision: account.hold.decision,
                }
            }
            _ => Basis::None,
        }
    }

    fn feed(self, hasher: &mut Hasher) -> Result<(), ProjectError> {
        match self {
            Basis::None => {
                hasher.update(&[0]);
            }
            Basis::Decision { state, decision } => {
                hasher.update(&[1]);
                field(hasher, state.name().as_bytes());
                json(hasher, &decision)?;
            }
            Basis::Finish(state) => {
                hasher.update(&[2]);
                field(
                    hasher,
                    if state.is_closed() || matches!(state, JobState::Discovered) {
                        state.name()
                    } else {
                        OPEN
                    }
                    .as_bytes(),
                );
            }
        }
        Ok(())
    }
}

fn field(hasher: &mut Hasher, bytes: &[u8]) {
    hasher.update(bytes);
    hasher.update(&[SEPARATOR]);
}

fn json(hasher: &mut Hasher, value: &impl Serialize) -> Result<(), ProjectError> {
    serde_json::to_writer(&mut *hasher, value).map_err(|_| ProjectError::StateMalformed {
        what: "confirmation",
    })?;
    hasher.update(&[SEPARATOR]);
    Ok(())
}

pub(super) fn confirmation(
    action: ActionId,
    command: &Command,
    count: usize,
    mut accounts: Vec<(AccountId, Basis)>,
) -> Result<Confirmation, ProjectError> {
    accounts.sort_unstable_by_key(|&(id, _)| id.get());
    let mut hasher = Hasher::new();
    field(&mut hasher, action.name().as_bytes());
    field(&mut hasher, command.domain().unwrap_or_default().as_bytes());
    json(&mut hasher, &command.choice())?;
    for (id, basis) in accounts {
        hasher.update(&id.get().to_le_bytes());
        basis.feed(&mut hasher)?;
    }
    let [a, b, c, d, ..] = *hasher.finalize().as_bytes();
    Ok(Confirmation {
        count: u32::try_from(count).unwrap_or(u32::MAX),
        set: u32::from_be_bytes([a, b, c, d]),
    })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/confirm/tests.rs"]
mod tests;
