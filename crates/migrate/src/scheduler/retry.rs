/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use time::{Duration, OffsetDateTime};

#[cfg(vandelay_tests)]
use crate::failpoint;
use crate::jobs::{FailureKind, JobState, Server, TaskKind};

const STEPS: u16 = 3;

pub const RETRY_DELAYS: [Duration; STEPS as usize] = [
    Duration::minutes(5),
    Duration::minutes(30),
    Duration::hours(2),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ladder([Duration; STEPS as usize]);

impl Ladder {
    pub const STANDARD: Ladder = Ladder(RETRY_DELAYS);

    #[cfg(not(vandelay_tests))]
    pub const fn from_env() -> Ladder {
        Ladder::STANDARD
    }

    #[cfg(vandelay_tests)]
    pub fn from_env() -> Ladder {
        failpoint::retry_seconds().map_or(Ladder::STANDARD, |seconds| {
            Ladder([Duration::seconds(i64::from(seconds)); STEPS as usize])
        })
    }

    fn delay(self, retries: u16) -> Option<Duration> {
        self.0.get(usize::from(retries)).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    pub number: u16,
    pub of: u16,
    pub at: OffsetDateTime,
}

impl Retry {
    pub const fn from_verdict(verdict: RetryVerdict) -> Option<Retry> {
        match verdict {
            RetryVerdict::Requeue {
                not_before,
                retries,
            } => Some(Retry {
                number: retries,
                of: STEPS,
                at: not_before.truncate_to_second(),
            }),
            RetryVerdict::Failed | RetryVerdict::NeedsDecision => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryVerdict {
    Requeue {
        not_before: OffsetDateTime,
        retries: u16,
    },
    Failed,
    NeedsDecision,
}

pub fn after_failure(
    kind: TaskKind,
    state: Option<JobState>,
    failure: FailureKind,
    refused: Option<Server>,
    retries: u16,
    delays: Ladder,
    now: OffsetDateTime,
) -> RetryVerdict {
    let next = (refused.is_none() && failure.retryable() && kind.ladder(state))
        .then(|| delays.delay(retries))
        .flatten();
    match next {
        Some(delay) => RetryVerdict::Requeue {
            not_before: now + delay,
            retries: retries.saturating_add(1),
        },
        None if kind.is_cutover() => RetryVerdict::NeedsDecision,
        None => RetryVerdict::Failed,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/retry/tests.rs"]
mod tests;
