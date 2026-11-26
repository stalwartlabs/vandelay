/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_engine::error::Error;
use vandelay_engine::imap::error::NoError;
use vandelay_engine::net::sasl::SIGN_IN_REFUSED;

use super::TaskOutcome;

const REFUSALS_THAT_STOP: usize = 3;
const REFUSED: [&str; 4] = [
    SIGN_IN_REFUSED,
    "authentication rejected: server returned 401",
    "authentication rejected: session enumerates no accounts",
    "auth: server returned 401",
];
const FAILED_WITH_NO: &str = " failed: server said NO: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    Source,
    Target,
}

impl Server {
    pub(crate) fn refusing(self, error: Option<&Error>) -> Option<Server> {
        error.is_some_and(is_refusal).then_some(self)
    }

    pub(crate) fn stop_text(self, refusal: &Error) -> String {
        let name = match self {
            Server::Source => "the source server",
            Server::Target => "Stalwart",
        };
        format!(
            "{name} refused the logins of {REFUSALS_THAT_STOP} accounts in a row, so the runner stopped and starts no more accounts; last refusal: {refusal}; check the credential, then run again (run --retry-failed for failed tasks, retry-step for a failed switch step)"
        )
    }
}

pub(super) fn is_refusal(error: &Error) -> bool {
    let Error::Connection(text) = error else {
        return false;
    };
    REFUSED.iter().any(|start| text.starts_with(start)) || refused_without_code(text)
}

fn refused_without_code(text: &str) -> bool {
    text.split_once(FAILED_WITH_NO)
        .is_some_and(|(login, answer)| {
            hashify::set!(login.as_bytes(), "LOGIN", "PLAIN", "XOAUTH2", "OAUTHBEARER")
                && !answer.starts_with('[')
                && !NoError::new(answer, None).is_transient()
        })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignedIn {
    pub source: bool,
    pub target: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RefusedRow {
    source: usize,
    target: usize,
}

impl RefusedRow {
    pub(crate) fn record(&mut self, outcome: &TaskOutcome) -> Option<Server> {
        let signed_in = outcome.signed_in;
        let Some(server) = outcome.refused else {
            if matches!(outcome.run.error, None | Some(Error::Partial(_))) {
                if signed_in.source {
                    self.source = 0;
                }
                if signed_in.target {
                    self.target = 0;
                }
            }
            return None;
        };
        let count = match server {
            Server::Source => &mut self.source,
            Server::Target => {
                if signed_in.source {
                    self.source = 0;
                }
                &mut self.target
            }
        };
        *count += 1;
        (*count == REFUSALS_THAT_STOP).then_some(server)
    }

    pub(crate) fn slots(self, parallel: usize) -> usize {
        let open = self.source.max(self.target);
        parallel.min(parallel.max(REFUSALS_THAT_STOP).saturating_sub(open))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/refusal/tests.rs"]
mod tests;
