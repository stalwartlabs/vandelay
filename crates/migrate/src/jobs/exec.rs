/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_engine::error::Error;
use vandelay_engine::sync::RunOutcome;

use super::failure::{Failure, FailureKind};
use super::machine::JobEvent;
use super::refusal::{Server, SignedIn};
use super::summary::AttemptSummary;
use super::task::{AttemptOutcome, TaskKind};
use super::verify::Verdict;

const PANICKED: &str = "job thread panicked";

#[derive(Debug)]
pub struct TaskOutcome {
    pub run: RunOutcome,
    pub event: Option<JobEvent>,
    pub meter_bytes: u64,
    pub summary: Option<AttemptSummary>,
    pub verdict: Option<Verdict>,
    pub refused: Option<Server>,
    pub signed_in: SignedIn,
    kind: Option<FailureKind>,
    panicked: bool,
}

impl TaskOutcome {
    pub fn new(run: RunOutcome) -> TaskOutcome {
        TaskOutcome {
            run,
            event: None,
            meter_bytes: 0,
            summary: None,
            verdict: None,
            refused: None,
            signed_in: SignedIn::default(),
            kind: None,
            panicked: false,
        }
    }

    pub fn rejected(text: String) -> TaskOutcome {
        TaskOutcome {
            kind: Some(FailureKind::TargetRejected),
            ..TaskOutcome::new(RunOutcome::failed(Error::Usage(text)))
        }
    }

    pub fn panicked() -> TaskOutcome {
        TaskOutcome {
            panicked: true,
            ..TaskOutcome::new(RunOutcome::failed(Error::Usage(PANICKED.into())))
        }
    }

    pub fn with_event(self, event: JobEvent) -> TaskOutcome {
        TaskOutcome {
            event: Some(event),
            ..self
        }
    }

    pub fn with_failure_kind(self, kind: FailureKind) -> TaskOutcome {
        TaskOutcome {
            kind: Some(kind),
            ..self
        }
    }

    pub fn with_meter(self, meter_bytes: u64) -> TaskOutcome {
        TaskOutcome {
            meter_bytes,
            ..self
        }
    }

    pub fn with_summary(self, summary: AttemptSummary) -> TaskOutcome {
        TaskOutcome {
            summary: Some(summary),
            ..self
        }
    }

    pub fn with_verdict(self, verdict: Verdict) -> TaskOutcome {
        TaskOutcome {
            verdict: Some(verdict),
            ..self
        }
    }

    pub fn with_refused(self, refused: Option<Server>) -> TaskOutcome {
        TaskOutcome { refused, ..self }
    }

    pub fn with_signed_in(self, signed_in: SignedIn) -> TaskOutcome {
        TaskOutcome { signed_in, ..self }
    }

    pub fn attempt(&self) -> AttemptOutcome {
        match &self.run.error {
            _ if self.panicked => AttemptOutcome::Panicked,
            None if self.run.summary.any_failed() => AttemptOutcome::Partial,
            None => AttemptOutcome::Ok,
            Some(Error::Cancelled) => AttemptOutcome::Drained,
            Some(_) => AttemptOutcome::Failed,
        }
    }

    pub fn failure(&self, during: TaskKind, attempts: u16) -> Option<Failure> {
        match &self.run.error {
            _ if self.panicked => Some(Failure::new(
                during,
                FailureKind::Internal,
                PANICKED.into(),
                attempts,
            )),
            None | Some(Error::Cancelled) => None,
            Some(error) => Some(match self.kind {
                Some(kind) => Failure::new(during, kind, error.to_string().into(), attempts),
                None => Failure::from_engine(during, error, attempts),
            }),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/exec/tests.rs"]
mod tests;
